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
