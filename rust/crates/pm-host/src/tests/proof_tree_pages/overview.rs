// 123 siblings, inserted backwards with ties across both default page boundaries.
// b001 has a 112-level chain and shares b123. b002 has only shared children.
const FIXTURE: &str = r#"
INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, owner_planner,
                  merged_source, merged_manifest_json, shared_prelude)
VALUES ('T', 'Tree', 'Root statement', '["Init"]', 'lean', 'Plan',
        'merged!', '{"files":[]}', 'prelude!'),
       ('U', 'Small', 'Other', '[]', 'lean', 'Plan', NULL, NULL, ''),
       ('E', 'Empty', 'Empty', '[]', 'lean', 'Plan', NULL, NULL, '');
INSERT INTO nodes(node_id, task_id, statement, imports, status)
VALUES ('root', 'T', 'Root statement', '[]', 'DECOMPOSED'),
       ('other', 'U', 'Other', '[]', 'OPEN');
INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, status, seq)
SELECT 'b' || lpad(i::text,3,'0'), 'T', 'root', 'Sibling ' || i, '[]',
       CASE WHEN i IN (1,2) THEN 'DECOMPOSED' WHEN i IN (3,4) THEN 'LEASED'
            WHEN i = 5 THEN 'NEEDS_REPLAN' WHEN i = 123 THEN 'VERIFIED' ELSE 'OPEN' END,
       10 + (i-1)/3
FROM generate_series(123,1,-1) i;
UPDATE nodes SET seq=100 WHERE node_id='b120';
UPDATE nodes SET claimed_by='Ada', lease_epoch=8,
    lease_expires_at=CASE WHEN node_id='b003' THEN 1 ELSE 4102444800 END WHERE status='LEASED';
UPDATE nodes SET version=2 WHERE node_id='b121';
UPDATE nodes SET statement=repeat('题', 4096) || 'Needle%_', dispatch_paused=1,
    depends_on='["d112"]' WHERE node_id='b122';
UPDATE nodes SET statement='NeedleOther', verified_body='body!', verified_helpers='helpers'
    WHERE node_id='b123';
INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, status, seq)
SELECT 'd' || lpad(i::text,3,'0'), 'T',
       CASE WHEN i=1 THEN 'b001' ELSE 'd' || lpad((i-1)::text,3,'0') END,
       CASE WHEN i=112 THEN 'NeedleXY' ELSE 'Chain' END, '[]',
       CASE WHEN i=112 THEN 'OPEN' ELSE 'DECOMPOSED' END, 200+i
FROM generate_series(1,112) i;
INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, status)
VALUES ('pruned','T','root','Needle%_', '[]','PRUNED');
INSERT INTO node_edges(task_id, parent_id, child_id)
VALUES ('T','b001','b123'), ('T','b002','d112'), ('T','b003','pruned'), ('T','root','b050');
INSERT INTO node_edges(task_id, parent_id, child_id)
SELECT 'T', 'b002', node_id FROM nodes WHERE task_id='T' AND node_id BETWEEN 'b003' AND 'b122';
INSERT INTO negative_cache(node_id, version, failure_class, strategy_fingerprint, tried_approach,
    lean_error_digest, verifiable_fact, recommended_action, model_family, compiler_fact, compiler_digest)
VALUES ('b122',1,'failed','','private','','','','','',''),
       ('b122',1,'retry','','','','','','','',''), ('b121',1,'old','','','','','','','','');
"#;

async fn legacy(host: &Host) {
    for path in ["/tasks/T", "/tasks/T?include_proofs=0"] {
        let summary = host.get("Plan", path, 200).await;
        assert_eq!(summary["nodes"].as_array().unwrap().len(), 236);
        assert_eq!(summary["pruned_nodes_count"], 1);
        assert!(summary.get("pending_proposals").is_some());
        assert!(summary.get("merged_source").is_none());
        assert!(summary.get("merged_manifest").is_none());
    }
    for path in ["/tasks/T?include_proofs=false"] {
        let summary = host.get("Ada", path, 200).await;
        assert!(summary.get("pending_proposals").is_some());
        assert!(summary.get("merged_source").is_none());
        assert!(summary.get("merged_manifest").is_none());
        assert_eq!(summary["nodes"].as_array().unwrap().len(), 236);
    }
    let full = host.get("Plan", "/tasks/T?include_proofs=1", 200).await;
    assert_eq!(full["nodes"].as_array().unwrap().len(), 237);
    assert_eq!(full["merged_source"], "merged!");
    assert_eq!(full["merged_manifest"], json!({"files":[]}));
    let full_alias = host.get("Plan", "/tasks/T?include_proofs=true", 200).await;
    assert_eq!(full_alias["nodes"].as_array().unwrap().len(), 237);
    assert_eq!(full_alias["merged_source"], "merged!");
    let prover = host.read("/tasks/T?include_proofs=1").await;
    assert_eq!(prover["nodes"].as_array().unwrap().len(), 237);
    assert!(prover.get("merged_source").is_none());
    assert!(prover.get("merged_manifest").is_none());
    let verified = host.read("/tasks/T/nodes/b123").await;
    assert_eq!(verified["verified_body"], "body!");
    assert_eq!(verified["verified_helpers"], "helpers");
}

fn items(page: &Value) -> &[Value] {
    let rows = page["items"].as_array().unwrap();
    for row in rows {
        assert!(row["statement"].as_str().unwrap().chars().count() <= 240);
        for key in [
            "imports",
            "depends_on",
            "verified_body",
            "verified_helpers",
            "glue_proof",
            "draft_checkpoint",
        ] {
            assert!(row.get(key).is_none(), "{key} sent in a list");
        }
    }
    rows
}

async fn overview(host: &Host) {
    let bootstrap = host.get("", "/web/bootstrap", 200).await;
    assert_eq!(bootstrap["task_tree_pages"], true);
    assert_eq!(bootstrap["task_editor_index"], true);
    assert_eq!(bootstrap["task_switcher"], true);
    let choices = host.read("/tasks?view=switcher").await;
    assert_eq!(
        choices,
        json!([
            {"task_id":"E","module_name":"Empty"},
            {"task_id":"T","module_name":"Tree"},
            {"task_id":"U","module_name":"Small"}
        ])
    );
    let editor = host.read("/tasks/T/tree?view=editor").await;
    let nodes = editor["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 236);
    assert!(nodes
        .iter()
        .all(|row| row["node_id"] != "pruned" && row.get("statement").is_none()));
    assert_eq!(
        nodes.iter().filter(|row| row["status"] == "LEASED").count(),
        1
    );
    assert_eq!(
        nodes.iter().filter(|row| row["status"] == "OPEN").count(),
        119
    );
    let overview = host.get("Plan", "/tasks/T/tree", 200).await;
    assert_eq!(overview["task_id"], "T");
    assert_eq!(overview["root"]["node_id"], "root");
    assert_eq!(overview["root"]["has_children"], true);
    assert_eq!(overview["pruned_nodes_count"], 1);
    assert_eq!(
        overview["counts"],
        json!({
            "ALL": 236, "OPEN": 119, "DECOMPOSED": 114, "LEASED": 1,
            "VERIFYING": 0, "NEEDS_REPLAN": 1, "VERIFIED": 1, "FAILED_HISTORY": 1, "PAUSED": 1
        })
    );
    assert_eq!(overview["total_leaves"], 122);
    assert_eq!(overview["verified_leaves"], 1);
    assert_eq!(overview["open_nodes"], 118);
    for field in [
        "nodes",
        "merged_source",
        "merged_manifest",
        "imports",
        "frozen_statement",
        "shared_prelude",
    ] {
        assert!(overview.get(field).is_none(), "overview included {field}");
    }
    let context = host
        .get("Plan", "/tasks/T/tree?include_context=1", 200)
        .await;
    assert!(context.get("merged_source").is_none());
    assert_eq!(context["shared_prelude"], "prelude!");
    assert_eq!(context["frozen_statement"], "Root statement");
    assert_eq!(context["imports"], json!(["Init"]));
    let small = host.read("/tasks/U/tree").await;
    assert_eq!(small["root"]["has_children"], false);
    assert_eq!(small["counts"]["ALL"], 1);
    let empty = host.read("/tasks/E/tree").await;
    assert_eq!(empty.get("root"), Some(&Value::Null));
    assert_eq!(empty["counts"]["ALL"], 0);
}
