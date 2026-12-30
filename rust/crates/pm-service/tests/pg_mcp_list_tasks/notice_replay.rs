#[tokio::test]
async fn postgres_notice_replay_delivery_acknowledgement_and_revoke_share_one_record() {
    use pm_data::McpProverRepository;
    use pm_domain::{NoticeFeedQuery, PublishNoticeDbParams};
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let publish = async |now| {
        repo.publish_global_notice(&PublishNoticeDbParams {
            publisher: "Plan".into(),
            request_key: "demo".into(),
            audience: "agent".into(),
            body: "New agenda".into(),
            level: "info".into(),
            public: false,
            action: "inform".into(),
            task_id: None,
            starts_at: None,
            expires_at: None,
            deadline: None,
            now,
        })
        .await
        .unwrap()
    };
    let first = publish(100.).await;
    let again = publish(101.).await;
    assert_eq!(first, again);
    let id = first.id;
    let list = async |who: &str, now| {
        repo.list_agent_notices(
            &NoticeFeedQuery {
                audience: "agent".into(),
                after_id: 0,
                latest: false,
                public_only: false,
                unread_only: true,
                member: Some(who.into()),
                record_delivery: true,
            },
            now,
        )
        .await
        .unwrap()
    };
    let (delivered, _schedule) = list("Ada", 102.).await;
    assert_eq!(delivered[0].id, id);
    repo.acknowledge_global_notice(id, "Ada", 103.)
        .await
        .unwrap();
    assert!(list("Ada", 104.).await.0.is_empty());
    assert_eq!(list("Bo", 104.).await.0[0].id, id);
    repo.revoke_global_notice(id, "Plan", 105.).await.unwrap();
    assert!(list("Bo", 106.).await.0.is_empty());
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM global_notices WHERE request_key='demo' AND revoked_at IS NOT NULL",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(count, 1);
    pool.close().await;
    cleanup.finish().await;
}
