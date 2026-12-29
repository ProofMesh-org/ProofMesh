use super::{build_host_router, lookup, run_with_pg_pool, spawn, HostConfig};
use pm_data::{PgPoolConfig, PgPoolHandle};
use reqwest::Client;
use serde_json::{json, Value};

struct Host {
    base: String,
    client: Client,
    secret: String,
}

impl Host {
    async fn start(db: PgPoolConfig) -> Self {
        let secret = pm_service::planner::generate_entity_id("tree").unwrap();
        let members = format!("Plan:Plan-{secret}:planner;Ada:Ada-{secret}:prover;Worker:Worker-{secret}:draft_verifier");
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", &db.dsn),
            ("PROOFMESH_RUST_PG_SCHEMA", db.schema.as_deref().unwrap()),
            ("PROOFMESH_CAPABILITIES", "core"),
            ("PROOFMESH_RUST_MEMBER_TOKENS", &members),
        ]))
        .unwrap();
        let base = spawn(build_host_router(&config).await.unwrap()).await;
        Self {
            base: format!("{base}/api"),
            client: Client::builder().no_proxy().build().unwrap(),
            secret,
        }
    }

    async fn read(&self, path: &str) -> Value {
        self.get("Ada", path, 200).await
    }

    async fn get(&self, actor: &str, path: &str, expected: u16) -> Value {
        let mut req = self.client.get(format!("{}{path}", self.base));
        if !actor.is_empty() {
            req = req.bearer_auth(format!("{actor}-{}", self.secret));
        }
        let response = req.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(status, expected, "{actor} GET {path}: {text:.256}");
        serde_json::from_str(&text).unwrap()
    }
}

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

#[tokio::test]
async fn proof_tree_pages_over_http() {
    run_with_pg_pool("pm_tree", |db, config| async move {
        // A list can return the right rows even if the binary omitted its indexes.
        let indexes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_indexes
             WHERE schemaname=current_schema() AND tablename='nodes'
               AND indexname IN ('nodes_active_branch_page', 'nodes_active_task_page', 'nodes_replanned_task')",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(indexes, 3);
        sqlx::raw_sql(FIXTURE).execute(db.pool()).await.unwrap();
        let host = &Host::start(config).await;
        legacy(host).await;
        overview(host).await;
        branches(host).await;
        search_and_path(host).await;
        boundaries(host).await;
        cursors(host, &db).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "8,462-leaf browser benchmark fixture"]
async fn large_proof_tree_over_http() {
    run_with_pg_pool("pm_large_tree", |db, config| async move {
        sqlx::raw_sql(include_str!("../../tests/fixtures/proof-tree-1351.sql"))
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

const VERIFYING_FIXTURE: &str = "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
                VALUES ('T','Demo','True','[]','lean');
             INSERT INTO nodes(task_id,node_id,statement,imports,status,lease_epoch,claimed_by,lease_expires_at,seq)
                VALUES ('T','older','True','[]','LEASED',2,'Ada:slot',1.,1),
                       ('T','future','True','[]','LEASED',2,'Ada:slot',4102444800.,2);
             INSERT INTO external_verification_jobs(job_id,operation,node_id,task_id,node_version,
                lease_epoch,agent_id,member_id,authenticated_member,submission_id,request_digest,
                payload_json,verifier_target,verifier_request_id,verifier_request_json,created_at,updated_at)
                SELECT 'vj_'||md5(node_id), 'submit_proof', node_id,'T',version,lease_epoch,
                       claimed_by,'Ada','Ada',node_id,'digest','{}','trusted','accepted-'||node_id,'{}',1,1
                FROM nodes WHERE task_id='T';
             UPDATE nodes SET status='VERIFYING',verifying_job_id='vj_'||md5(node_id) WHERE task_id='T';";

#[tokio::test]
async fn verifying_pages_preserve_locked_nodes_without_disclosing_job_or_lease() {
    run_with_pg_pool("pm_pages_wait", |db, config| async move {
        sqlx::raw_sql(VERIFYING_FIXTURE)
            .execute(db.pool())
            .await
            .unwrap();
        let h = &Host::start(config).await;
        let counts = h.read("/tasks/T/tree").await;
        assert_eq!(counts["counts"]["ALL"], 2);
        assert_eq!(counts["counts"]["VERIFYING"], 2);
        assert_eq!(counts["counts"]["LEASED"], 0);
        assert_eq!(counts["counts"]["OPEN"], 0);
        let editor = h.read("/tasks/T/tree?view=editor").await;
        assert_eq!(editor["nodes"].as_array().unwrap().len(), 2);
        for node in editor["nodes"].as_array().unwrap() {
            assert_eq!(node["status"], "VERIFYING");
            assert!(node.get("claimed_by").is_none());
            assert!(node.get("lease_epoch").is_none());
            assert!(node.get("lease_expires_at").is_none());
            assert!(node.get("verifying_job_id").is_none());
        }
        let found = pages(h, "/tasks/T/nodes?status=VERIFYING&limit=1", &[1, 1]).await;
        assert_eq!(found[0]["node_id"], "older");
        assert_eq!(found[1]["node_id"], "future");
        for row in found {
            assert_eq!(row["status"], "VERIFYING");
            assert_eq!(row["draft_lease_matches"], false);
            assert!(row["claimed_by"].is_null());
            assert!(row["lease_epoch"].is_null());
            assert!(row["lease_expires_at"].is_null());
            assert!(row.get("verifying_job_id").is_none());
            assert!(row.get("job_id").is_none());
        }
        let private = h.read("/tasks/T/nodes?status=VERIFYING&q=Ada").await;
        assert!(items(&private).is_empty());
    })
    .await;
}
