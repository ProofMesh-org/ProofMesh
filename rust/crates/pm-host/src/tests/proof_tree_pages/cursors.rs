async fn boundaries(host: &Host) {
    for path in [
        "/tasks?view=switcher",
        "/tasks/T/tree?view=editor",
        "/tasks/T/tree",
        "/tasks/T/nodes?status=FAILED_HISTORY",
        "/tasks/T/nodes/b122/path",
        "/tasks/T/nodes?limit=0",
    ] {
        host.get("", path, 401).await;
        host.get("Worker", path, 403).await;
    }
    for path in [
        "/tasks/missing/tree",
        "/tasks/missing/nodes",
        "/tasks/T/nodes?parent_node_id=other",
        "/tasks/T/nodes?parent_node_id=pruned",
        "/tasks/T/nodes/other/path",
        "/tasks/T/nodes/pruned/path",
    ] {
        host.get("Ada", path, 404).await;
    }
    for path in [
        "/tasks?view=switcher&ready_only=true",
        "/tasks?view=switcher&managed_only=true",
        "/tasks?view=switcher&view=switcher",
        "/tasks/T/tree?view=editor&include_context=1",
    ] {
        host.get("Ada", path, 400).await;
    }
    host.get("Ada", "/tasks/T/nodes?after=garbage", 400).await;
    host.get("Ada", "/tasks/T/nodes?limit=101", 400).await;
    host.get("Ada", "/tasks/T/nodes/b122/path?limit=101", 400)
        .await;
    host.get("Ada", "/tasks/T/nodes?limit=0", 400).await;
}

async fn cursors(host: &Host, db: &PgPoolHandle) {
    // Moving a shared edge invalidates the cursor even if the node survives.
    let pool = db.pool();
    let mixed = "/tasks/T/nodes?parent_node_id=b001&limit=1";
    let edge = host.read(mixed).await;
    assert_eq!(edge["task_id"], "T");
    assert_eq!(items(&edge).len(), 1);
    assert_eq!(edge["items"][0]["node_id"], "b123");
    assert_eq!(edge["items"][0]["is_shared"], true);
    let next = format!("{mixed}&after={}", edge["next_cursor"].as_str().unwrap());
    let child = host.read(&next).await;
    assert_eq!(child["items"][0]["node_id"], "d001");
    assert_eq!(child.get("next_cursor"), Some(&Value::Null));
    sqlx::query(
        "UPDATE node_edges SET parent_id='b002' WHERE parent_id='b001' AND child_id='b123'",
    )
    .execute(pool)
    .await
    .unwrap();
    host.get("Ada", &next, 409).await;

    // A replan outside the first page invalidates a task-wide search but
    // leaves a branch with an unchanged parent and anchor usable.
    let all = "/tasks/T/nodes?status=ALL&limit=100";
    let first = host.read(all).await;
    assert_eq!(items(&first).len(), 100);
    let after = first["next_cursor"].as_str().unwrap();
    host.get("Ada", &format!("/tasks/U/nodes?after={after}"), 400)
        .await;
    let next = format!("{all}&after={after}");
    let second = host.read(&next).await;
    assert_eq!(items(&second).len(), 100);
    assert_eq!(second["items"][0]["node_id"], "b100");
    let branch = host.read(BRANCH).await;
    let branch_after = branch["next_cursor"].as_str().unwrap();
    sqlx::query(
        "UPDATE nodes SET replan_count=replan_count+1, version=version+1 WHERE node_id='d112'",
    )
    .execute(pool)
    .await
    .unwrap();
    host.get("Ada", &next, 409).await;
    let continued = host.read(&format!("{BRANCH}&after={branch_after}")).await;
    assert_eq!(continued["items"][0]["node_id"], "b051");

    let query = "/tasks/T/nodes?q=chain&status=DECOMPOSED&limit=1";
    let search = host.read(query).await;
    let token = search["next_cursor"].as_str().unwrap();
    for scope in ["/tasks/T/nodes?q=other&status=DECOMPOSED", BRANCH] {
        host.get("Ada", &format!("{scope}&after={token}"), 400)
            .await;
    }
    let page = host.read(BRANCH).await;
    let after = page["next_cursor"].as_str().unwrap();
    host.get(
        "Ada",
        &format!("/tasks/T/nodes?parent_node_id=b001&after={after}"),
        400,
    )
    .await;
    let next = format!("{BRANCH}&after={after}");
    // Replanning a search anchor must not invalidate an unrelated branch cursor.
    sqlx::query("UPDATE nodes SET version=version+1 WHERE node_id='d001'")
        .execute(pool)
        .await
        .unwrap();
    host.get("Ada", &format!("{query}&after={token}"), 409)
        .await;
    assert_eq!(host.read(&next).await["items"][0]["node_id"], "b051");
    // The parent version changes even when the last item in page 1 survives.
    sqlx::query("UPDATE nodes SET version=version+1 WHERE node_id='root'")
        .execute(pool)
        .await
        .unwrap();
    host.get("Ada", &next, 409).await;
    let refreshed = host.read(BRANCH).await;
    let after = refreshed["next_cursor"].as_str().unwrap();
    sqlx::query("UPDATE nodes SET status='PRUNED' WHERE node_id='b050'")
        .execute(pool)
        .await
        .unwrap();
    host.get("Ada", &format!("{BRANCH}&after={after}"), 409)
        .await;
    assert_eq!(host.read(BRANCH).await["items"][49]["node_id"], "b051");
}
