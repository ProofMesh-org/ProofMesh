const BRANCH: &str = "/tasks/T/nodes?parent_node_id=root";

async fn pages(host: &Host, base: &str, sizes: &[usize]) -> Vec<Value> {
    let mut path = base.to_owned();
    let mut rows = Vec::new();
    for (index, &size) in sizes.iter().enumerate() {
        let page = host.read(&path).await;
        let batch = items(&page);
        assert_eq!(batch.len(), size);
        rows.extend_from_slice(batch);
        if index + 1 == sizes.len() {
            assert_eq!(page.get("next_cursor"), Some(&Value::Null));
        } else {
            path = format!("{base}&after={}", page["next_cursor"].as_str().unwrap());
        }
    }
    rows
}

async fn check_path(host: &Host, task: &str, ids: Vec<String>) {
    let mut target = json!(ids[0]);
    for expected in ids.chunks(50) {
        let id = target.as_str().unwrap();
        let page = host.read(&format!("/tasks/{task}/nodes/{id}/path")).await;
        assert_eq!(page["task_id"], task);
        let rows = items(&page);
        assert_eq!(rows.len(), expected.len());
        for (row, id) in rows.iter().zip(expected) {
            assert_eq!(row["node_id"], *id);
        }
        target = page.get("next_parent_id").unwrap().clone();
    }
    assert!(target.is_null());
}

async fn branches(host: &Host) {
    let rows = pages(host, BRANCH, &[50, 50, 23]).await;
    let order = (1..=119).chain(121..=123).chain([120]);
    for (row, i) in rows.iter().zip(order) {
        assert_eq!(row["node_id"], format!("b{i:03}"));
        assert_eq!(row["is_shared"], false);
        assert_eq!(row["parent_node_id"], "root");
    }
    assert_eq!(rows[1]["has_children"], true);
    assert_eq!(rows[2]["has_children"], false);
    assert_eq!(rows[2]["status"], "OPEN");
    assert!(rows[2]["claimed_by"].is_null());
    assert_eq!(rows[2]["draft_lease_matches"], false);
    assert_eq!(rows[3]["draft_lease_matches"], true);
    assert_eq!(rows[3]["lease_epoch"], 8);
    assert_eq!(rows[3]["claimed_by"], "Ada");
    let leaf = host.read("/tasks/T/nodes?parent_node_id=b003").await;
    assert!(items(&leaf).is_empty());
    assert_eq!(leaf.get("next_cursor"), Some(&Value::Null));

    let shared = pages(host, "/tasks/T/nodes?parent_node_id=b002", &[50, 50, 21]).await;
    let order = (3..=119)
        .chain([121, 122, 120])
        .map(|i| (format!("b{i:03}"), "root"))
        .chain([("d112".to_owned(), "d111")]);
    for (row, (id, parent)) in shared.iter().zip(order) {
        assert_eq!(row["node_id"], id);
        assert_eq!(row["is_shared"], true);
        assert_eq!(row["parent_node_id"], parent);
    }
}

async fn search_and_path(host: &Host) {
    let found = pages(host, "/tasks/T/nodes?q=needle&status=OPEN&limit=1", &[1, 1]).await;
    let row = &found[0];
    assert_eq!(row["node_id"], "b122");
    assert_eq!(row["ancestor_ids"], json!(["root"]));
    assert_eq!(row["ancestors_truncated"], false);
    assert_eq!(row["has_failure_history"], true);
    let tip = &found[1];
    assert_eq!(tip["node_id"], "d112");
    assert_eq!(
        tip["ancestor_ids"],
        json!(["d104", "d105", "d106", "d107", "d108", "d109", "d110", "d111"])
    );
    assert_eq!(tip["ancestors_truncated"], true);
    for filter in ["q=needle%25_", "status=PAUSED", "status=FAILED_HISTORY"] {
        let found = host.read(&format!("/tasks/T/nodes?{filter}")).await;
        assert_eq!(items(&found).len(), 1);
        assert_eq!(found["items"][0]["node_id"], "b122");
    }
    let detail = host.read("/tasks/T/nodes/b122").await;
    assert_eq!(
        detail["statement"],
        format!("{}Needle%_", "题".repeat(4096))
    );
    assert_eq!(detail["depends_on"], json!(["d112"]));
    let mut expected: Vec<_> = (1..=112).rev().map(|i| format!("d{i:03}")).collect();
    expected.extend(["b001".to_owned(), "root".to_owned()]);
    check_path(host, "T", expected).await;
}
