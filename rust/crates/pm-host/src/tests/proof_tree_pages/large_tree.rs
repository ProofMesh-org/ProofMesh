#[tokio::test]
#[ignore = "8,462-leaf browser benchmark fixture"]
async fn large_proof_tree_over_http() {
    run_with_pg_pool("pm_large_tree", |db, config| async move {
        sqlx::raw_sql(include_str!("../../../tests/fixtures/proof-tree-1351.sql"))
            .execute(db.pool())
            .await
            .unwrap();
        let host = &Host::start(config).await;
        let overview = host.read("/tasks/T-1351/tree").await;
        assert_eq!(overview["counts"]["ALL"], 8723);
        assert_eq!(overview["counts"]["OPEN"], 155);
        assert_eq!(overview["total_leaves"], 8462);
        assert_eq!(overview["verified_leaves"], 8306);
        assert_eq!(overview["open_nodes"], 154);
        assert_eq!(overview["root"]["node_id"], "root");
        assert!(overview.get("nodes").is_none());
        assert!(overview.get("merged_source").is_none());

        let root = pages(
            host,
            "/tasks/T-1351/nodes?parent_node_id=root",
            &[50, 50, 40],
        )
        .await;
        for (i, row) in root.iter().enumerate() {
            assert_eq!(row["node_id"], format!("b{:03}", i + 1));
        }
        let open = pages(host, "/tasks/T-1351/nodes?status=OPEN", &[50, 50, 50, 5]).await;
        for (row, i) in open.iter().zip((8307..=8462).filter(|i| *i != 8460)) {
            assert_eq!(row["node_id"], format!("leaf{i}"));
        }
        let shared = pages(
            host,
            "/tasks/T-1351/nodes?parent_node_id=b002",
            &[50, 50, 31],
        )
        .await;
        assert_eq!(shared[130]["node_id"], "leaf8461");
        let found = pages(
            host,
            "/tasks/T-1351/nodes?q=deepneedle1351&status=OPEN",
            &[1],
        )
        .await;
        assert_eq!(found[0]["node_id"], "leaf8462");
        assert_eq!(found[0]["ancestors_truncated"], true);
        assert_eq!(found[0]["has_failure_history"], true);
        assert_eq!(shared[130]["is_shared"], true);
        let detail = host.read("/tasks/T-1351/nodes/leaf8462").await;
        assert_eq!(detail["depends_on"], json!(["leaf0001"]));
        let proof = host.read("/tasks/T-1351/nodes/leaf0001").await;
        assert_eq!(proof["verified_body"], "SYNTHETIC-DETAIL-ONLY");
        let mut ids = vec!["leaf8462".to_owned()];
        ids.extend((1..=120).rev().map(|i| format!("d{i}")));
        ids.extend(["b140".to_owned(), "root".to_owned()]);
        check_path(host, "T-1351", ids).await;
    })
    .await;
}
