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
