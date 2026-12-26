//! PostgreSQL 16 contract for reviewed, display-only contribution rollups.
use pm_data::{ClusterRepository, ContributionRollups, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::ClusterLiveRaw;
use serde_json::{json, to_value};
use std::collections::BTreeMap;

#[path = "common/test_schema.rs"]
mod test_schema;

async fn fixture() -> Option<(String, String, PgPoolHandle, PgRepositories)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_rollup").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    sqlx::raw_sql(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
               VALUES (42,'Ada','gh-42','["prover"]',40);
           INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
               VALUES ('t','Demo','True','[]','lean');
           INSERT INTO nodes(task_id,node_id,status,statement,imports,contributor) VALUES
               ('t','root','DECOMPOSED','True','[]','Ada'),
               ('t','leaf','VERIFIED','True','[]','Ada:agent'),
               ('t','other','VERIFIED','True','[]','ada:agent'),
               ('t','current','VERIFIED','True','[]','gh-42');
           INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,
               last_activity_at,ended_at,active_seconds,outcome) VALUES
               ('t','leaf','Ada:agent','Ada',80,86,86,6,'VERIFIED'),
               ('t','other','ada:agent','ada',90,92,92,2,'VERIFIED');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    Some((dsn, schema, pool, repo))
}

async fn projections(repo: &PgRepositories) -> [ClusterLiveRaw; 2] {
    [
        repo.leaderboard_projection(100., 10.).await.unwrap(),
        repo.live_projection_with_details(100., 10., true, true)
            .await
            .unwrap(),
    ]
}

async fn approve(repo: &PgRepositories) -> PgRepositories {
    let preview = repo
        .preview_contribution_rollup("Ada", 42, "OPS-123")
        .await
        .unwrap();
    assert_eq!(preview["node_count"], 2);
    assert_eq!(preview["session_count"], 1);
    let approval = &preview["approval"];
    assert_eq!(approval["legacy_member"], "Ada");
    assert_eq!(approval["github_id"], 42);
    assert_eq!(approval["review_ref"], "OPS-123");
    let rollups = ContributionRollups::parse(&json!([approval]).to_string()).unwrap();
    repo.clone().with_contribution_rollups(rollups)
}

#[tokio::test]
async fn exact_history_is_display_only_and_new_contributions_need_fresh_review() {
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    let original = projections(&repo).await;
    let approved = approve(&repo).await;
    let expected = BTreeMap::from([("Ada".to_owned(), "gh-42".to_owned())]);
    for (before, after) in original.into_iter().zip(projections(&approved).await) {
        assert!(before.contribution_rollups.by_member.is_empty());
        assert_eq!(after.contribution_rollups.by_member, expected);
        assert_eq!(after.contributions, before.contributions);
        assert_eq!(
            after.contributions.nodes[1].contributor.as_deref(),
            Some("Ada:agent")
        );
        assert_eq!(after.contributions.sessions[0].member_key, "Ada");
        let serialized = to_value(after).unwrap();
        assert!(serialized.get("contribution_rollups").is_none());
        assert_eq!(serialized, to_value(before).unwrap());
    }

    // An edit with unchanged row counts and a new contribution both need review.
    for (change, nodes) in [
        (
            "UPDATE nodes SET verified_body='corrected' WHERE node_id='leaf'",
            2,
        ),
        (
            "UPDATE contribution_sessions SET active_seconds=5 WHERE node_id='leaf'",
            2,
        ),
        (
            "INSERT INTO nodes(task_id,node_id,status,statement,imports,contributor)
             VALUES ('t','new','VERIFIED','True','[]','Ada')",
            3,
        ),
    ] {
        let current = approve(&repo).await;
        sqlx::query(change).execute(pool.pool()).await.unwrap();
        let next = repo
            .preview_contribution_rollup("Ada", 42, "OPS-123")
            .await
            .unwrap();
        assert_eq!(next["node_count"], nodes);
        for raw in projections(&current).await {
            assert!(raw.contribution_rollups.by_member.is_empty(), "{change}");
        }
    }
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn revoked_legacy_sources_share_a_target_but_expire_independently() {
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "UPDATE nodes SET contributor='old-' || node_id || ':agent' WHERE node_id IN ('leaf','other');
         UPDATE contribution_sessions SET member_key='old-' || node_id, agent_id='old-' || node_id || ':agent';
         INSERT INTO member_tokens(token_id,token_hash,token_hint,member_id,role,created_at,revoked_at)
             VALUES ('tok_012345abcdef','one','unused','old-leaf','prover',50,90),
                    ('tok_abcdef012345','two','unused','old-other','prover',50,95);
         CREATE FUNCTION reject_auth_write() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'unexpected write to %', TG_TABLE_NAME; END; $$;
         CREATE TRIGGER no_writes BEFORE INSERT OR UPDATE OR DELETE ON github_members
             FOR EACH STATEMENT EXECUTE FUNCTION reject_auth_write();
         CREATE TRIGGER no_writes BEFORE INSERT OR UPDATE OR DELETE ON member_tokens
             FOR EACH STATEMENT EXECUTE FUNCTION reject_auth_write();",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut approvals = Vec::new();
    let mut expected = BTreeMap::new();
    for (source, ticket) in [("old-leaf", "OPS-124"), ("old-other", "OPS-125")] {
        let same_name = repo.preview_contribution_rollup(source, 42, ticket).await;
        assert!(same_name.is_err());
        let preview = repo
            .preview_legacy_token_rollup(source, 42, "gh-42", ticket)
            .await
            .unwrap();
        assert_eq!(preview["node_count"], 1);
        assert_eq!(preview["session_count"], 1);
        assert_eq!(preview["approval"]["review_ref"], ticket);
        approvals.push(preview["approval"].clone());
        expected.insert(source.to_owned(), "gh-42".to_owned());
    }
    let rollups = ContributionRollups::parse(&json!(approvals).to_string()).unwrap();
    let approved = repo.clone().with_contribution_rollups(rollups);
    let original = projections(&repo).await;
    for (before, after) in original.into_iter().zip(projections(&approved).await) {
        assert_eq!(after.contribution_rollups.by_member, expected);
        assert_eq!(before.contributions, after.contributions);
    }
    sqlx::query("UPDATE contribution_sessions SET active_seconds=5 WHERE node_id='leaf'")
        .execute(pool.pool())
        .await
        .unwrap();
    expected.remove("old-leaf");
    for raw in projections(&approved).await {
        assert_eq!(raw.contribution_rollups.by_member, expected);
    }
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn token_rollup_requires_exact_revoked_legacy_id_and_unambiguous_github_target() {
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    let preview = || repo.preview_legacy_token_rollup("Ada", 42, "Main", "OPS-126");
    sqlx::query("UPDATE github_members SET login='Main',member_id='Main' WHERE github_id=42")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(preview().await.is_err());
    sqlx::raw_sql(
        "INSERT INTO member_tokens(token_id,token_hash,token_hint,member_id,role,created_at,revoked_at,expires_at)
             VALUES ('pat_012345abcdef','pat','tok_012345abcdef','Ada','prover',50,90,NULL),
                    ('tok_012345ABCDEf','case','hint','Ada','prover',50,90,NULL),
                    ('tok_012345abcde','short','hint','Ada','prover',50,90,NULL),
                    ('tok_012345abcdef','other','hint','ada','prover',50,90,NULL),
                    ('tok_123456abcdef','expired','hint','Ada','prover',50,NULL,90);",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(preview().await.is_err());
    sqlx::query("UPDATE member_tokens SET revoked_at=95 WHERE token_id='tok_123456abcdef'")
        .execute(pool.pool())
        .await
        .unwrap();
    let approval = preview().await.unwrap()["approval"].clone();
    assert_eq!(approval["legacy_token_target"], "Main");
    assert!(!approval.to_string().contains("tok_123456abcdef"));
    let rollups = ContributionRollups::parse(&json!([approval]).to_string()).unwrap();
    let approved = repo.clone().with_contribution_rollups(rollups);
    let raw = approved.leaderboard_projection(100., 10.).await.unwrap();
    assert_eq!(raw.contribution_rollups.by_member["Ada"], "Main");
    sqlx::query("UPDATE member_tokens SET revoked_at=96 WHERE token_id='tok_123456abcdef'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_ne!(preview().await.unwrap()["approval"], approval);
    for raw in projections(&approved).await {
        assert!(raw.contribution_rollups.by_member.is_empty());
    }
    sqlx::query("UPDATE member_tokens SET revoked_at=95 WHERE token_id='tok_123456abcdef'")
        .execute(pool.pool())
        .await
        .unwrap();
    for block in [
        "UPDATE github_members SET login='Other' WHERE github_id=42",
        r#"UPDATE github_members SET login='Main' WHERE github_id=42;
           INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
           VALUES (43,'mAIN','gh-43','["prover"]',45)"#,
    ] {
        sqlx::raw_sql(block).execute(pool.pool()).await.unwrap();
        assert!(preview().await.is_err(), "{block}");
        for raw in projections(&approved).await {
            assert!(raw.contribution_rollups.by_member.is_empty(), "{block}");
        }
    }
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn conflicting_accounts_and_active_sources_block_preview_and_existing_approval() {
    let Some((dsn, schema, pool, repo)) = fixture().await else {
        return;
    };
    let approved = approve(&repo).await;
    for (block, restore) in [
        (
            r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
               VALUES (44,'aDa','gh-44','["prover"]',45)"#,
            "DELETE FROM github_members WHERE github_id=44",
        ),
        (
            "UPDATE github_members SET roles='[null]' WHERE github_id=42",
            r#"UPDATE github_members SET roles='["prover"]' WHERE github_id=42"#,
        ),
        (
            "UPDATE github_members SET roles='[]' WHERE github_id=42",
            r#"UPDATE github_members SET roles='["prover"]' WHERE github_id=42"#,
        ),
        (
            "UPDATE github_members SET roles='malformed' WHERE github_id=42",
            r#"UPDATE github_members SET roles='["prover"]' WHERE github_id=42"#,
        ),
        (
            "INSERT INTO prover_instances(member_id,slot,agent_id,session_hash)
             VALUES ('ada',1,'ada:1','sample')",
            "UPDATE prover_instances SET enabled=0 WHERE member_id='ada'",
        ),
        (
            "UPDATE nodes SET status='LEASED',claimed_by='ADA:1' WHERE node_id='other'",
            "UPDATE nodes SET status='VERIFIED',claimed_by=NULL WHERE node_id='other'",
        ),
        (
            "INSERT INTO member_tokens(token_id,token_hash,token_hint,member_id,role,created_at)
             VALUES ('old','sample','hint','ADA','prover',50)",
            "UPDATE member_tokens SET revoked_at=90 WHERE token_id='old'",
        ),
        (
            r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
               VALUES (43,'Other','Ada','["prover"]',45)"#,
            "DELETE FROM github_members WHERE github_id=43",
        ),
        (
            "UPDATE github_members SET member_id='gh-43' WHERE github_id=42",
            "UPDATE github_members SET member_id='gh-42' WHERE github_id=42",
        ),
        (
            "UPDATE github_members SET login='Other' WHERE github_id=42",
            "UPDATE github_members SET login='Ada' WHERE github_id=42",
        ),
        (
            "UPDATE contribution_sessions SET ended_at=NULL WHERE node_id='leaf'",
            "UPDATE contribution_sessions SET ended_at=86 WHERE node_id='leaf'",
        ),
        (
            "UPDATE contribution_sessions SET outcome='ACTIVE' WHERE node_id='leaf'",
            "UPDATE contribution_sessions SET outcome='VERIFIED' WHERE node_id='leaf'",
        ),
    ] {
        sqlx::query(block).execute(pool.pool()).await.unwrap();
        assert!(
            repo.preview_contribution_rollup("Ada", 42, "OPS-123")
                .await
                .is_err(),
            "{block}"
        );
        for raw in projections(&approved).await {
            assert!(raw.contribution_rollups.by_member.is_empty(), "{block}");
        }
        sqlx::query(restore).execute(pool.pool()).await.unwrap();
        let restored = approved.leaderboard_projection(100., 10.).await.unwrap();
        assert!(
            restored.contribution_rollups.by_member.contains_key("Ada"),
            "{restore}"
        );
    }
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
