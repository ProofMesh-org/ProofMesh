use super::*;

pub(super) async fn check_member_fence(pool: &PgPoolHandle, repo: &PgRepositories, now: f64) {
    use pm_data::AccountAdminRepository;
    let db = pool.pool();
    sqlx::query(r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at) VALUES(724,'fixture','Quota','["prover"]',0)"#).execute(db).await.unwrap();
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,priority) VALUES('quota','Demo.Quota','True','[]','lean',10)").execute(db).await.unwrap();
    sqlx::query("INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES('quota','quota_1','OPEN','True','[]'),('quota','quota_2','OPEN','True','[]')").execute(db).await.unwrap();
    let direct = ClaimNodeRequest {
        node_id: "quota_1".into(),
        member_key: "Quota".into(),
        agent_id: "Quota".into(),
        max_active_leases_per_member: Some(1),
        now,
        lease_ttl_seconds: 600.,
        initial_activity_ttl_seconds: 300.,
        ..Default::default()
    };
    let next = ClaimNextNodeRequest {
        task_ids: Some(vec!["quota".into()]),
        member_key: "Quota".into(),
        agent_id: "Quota:unregistered".into(),
        max_active_leases_per_member: Some(1),
        now,
        lease_ttl_seconds: 600.,
        initial_activity_ttl_seconds: 300.,
        ..Default::default()
    };
    let (a, b) = tokio::join!(repo.claim_node(&direct), repo.claim_next_node(&next));
    let loser = match (a, b) {
        (Ok(_), Err(e)) | (Err(e), Ok(Some(_))) => e,
        other => panic!("expected exactly one lease: {other:?}"),
    };
    assert!(matches!(loser,DataError::Conflict(msg) if msg.contains("LEASE_LIMIT_REACHED")));
    repo.manage_github(
        "admin",
        GitHubManagement::Membership {
            uid: 724,
            roles: None,
        },
        &LegacyMembers::default(),
        now + 1.,
    )
    .await
    .unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM contribution_sessions WHERE member_key='Quota' AND outcome='ACTIVE'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(count, 0);
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE task_id='quota' AND status='OPEN' AND claimed_by IS NULL",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(open, 2);
    assert!(
        matches!(repo.claim_next_node(&next).await,Err(DataError::Conflict(msg)) if msg=="member removed")
    );
}
