//! #969: public project visibility, anonymous/unbound-web read-only browsing,
//! private 404 isolation, and strict write/credential guards.

use super::{probe, Host, CONFIG_SHA256, CONTENT_SHA256, REPORT};
use pm_data::{PgPoolConfig, PgPoolHandle};
use pm_service::auth::sha256_bearer;
use reqwest::Method;
use serde_json::{json, Value};

async fn send_raw(
    host: &Host,
    header_name: &str,
    header_value: &str,
    method: Method,
    path: &str,
    body: &Value,
    expected: u16,
) -> Value {
    let mut req = host
        .client
        .request(method.clone(), format!("{}{path}", host.base))
        .header(header_name, header_value);
    if method != Method::GET {
        req = req
            .header("Content-Type", "application/json")
            .body(body.to_string());
    }
    let response = req.send().await.unwrap();
    let actual = response.status();
    if actual.is_success() {
        assert_eq!(response.headers()["cache-control"], "no-store");
        if method == Method::GET {
            assert_eq!(response.headers()["vary"], "Authorization, Cookie");
        }
    }
    let text = response.text().await.unwrap();
    assert_eq!(actual.as_u16(), expected, "{method} {path}: {text}");
    serde_json::from_str(&text).unwrap()
}

pub(super) async fn exercise(host: &Host, dsn: &str, schema: &str, manifest: &Value) {
    // Reject invalid visibility values.
    let bad_vis = json!({
        "project_id": "bad-vis",
        "title": "Bad",
        "visibility": "unlisted"
    });
    assert_eq!(
        host.post("Plan", "", &bad_vis, 400).await["error"],
        "invalid_project_json"
    );

    // Create one public project owned by Plan with Author as sole member.
    // Ada and Admin are non-members.
    let public_req = json!({
        "project_id": "public-lab",
        "title": "Public Lab",
        "members": ["Author"],
        "visibility": "public"
    });
    let created = host.post("Plan", "", &public_req, 200).await;
    assert_eq!(
        created,
        json!({"project_id":"public-lab","owner_id":"Plan","visibility":"public"})
    );

    let binding = json!({"expected_revision":0,"enabled":true,"manifest":manifest});
    host.call(
        "Plan",
        Method::PUT,
        "/public-lab/benches/parity-725",
        &binding,
        200,
    )
    .await;
    host.post("Plan", "/public-lab/work", &probe("probe"), 200)
        .await;
    host.post(
        "Plan",
        "/public-lab/knowledge",
        &json!({
            "entry_id": "pub-1",
            "kind": "note",
            "title": "Public note",
            "content": "visible to all",
            "tags": ["public"]
        }),
        200,
    )
    .await;
    let claim = json!({"work_version":1,"expected_epoch":0});
    host.post("Author", "/public-lab/work/probe/claim", &claim, 200)
        .await;
    let report = json!({
        "work_version": 1,
        "lease_epoch": 1,
        "request_id": "pub-r1",
        "kind": "probe_report",
        "input_fingerprint": format!("sha256:{CONFIG_SHA256}"),
        "config_sha256": CONFIG_SHA256,
        "evidence_level": "numerical",
        "content": REPORT
    });
    let receipt = host
        .post("Author", "/public-lab/work/probe/deliveries", &report, 200)
        .await;
    let delivery_id = receipt["delivery_id"].as_str().unwrap();
    let delivery_path = format!("/public-lab/deliveries/{delivery_id}");
    let accept = json!({"version":1,"decision":"accepted","note":"Publicly browsable"});
    host.post("Plan", &format!("{delivery_path}/review"), &accept, 200)
        .await;

    // Seed an active unbound pm_web_* browser session in PostgreSQL.
    let unbound_secret = format!("pm_web_{}", "u".repeat(43));
    let forged_secret = format!("pm_web_{}", "f".repeat(43));
    let unbound_cookie = format!("__Host-proofmesh_session={unbound_secret}");
    let forged_cookie = format!("__Host-proofmesh_session={forged_secret}");
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(schema))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO github_sessions(session_hash,github_id,login,expires_at)
         VALUES($1,9001,'unbound-viewer',4102444800.0)",
    )
    .bind(sha256_bearer(&unbound_secret))
    .execute(pool.pool())
    .await
    .unwrap();
    pool.close().await;

    // Anonymous and non-member Admin see only the public project in the list.
    for actor in ["", "Admin"] {
        let listed = host.get(actor, "", 200).await;
        let items = listed["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "actor={actor}: {listed}");
        assert_eq!(items[0]["project_id"], "public-lab");
        assert_eq!(items[0]["visibility"], "public");
        assert!(items[0].get("members").is_none());
    }

    // Anonymous, non-member Ada, and non-member Admin can read all public routes.
    for actor in ["", "Ada", "Admin"] {
        let detail = host.get(actor, "/public-lab", 200).await;
        assert_eq!(detail["visibility"], "public");
        assert!(detail.get("members").is_none());
        let works = host.get(actor, "/public-lab/work", 200).await;
        assert_eq!(works["items"][0]["work_id"], "probe");
        let work = host.get(actor, "/public-lab/work/probe", 200).await;
        assert_eq!(work["status"], "ACCEPTED");
        let deliveries = host.get(actor, "/public-lab/deliveries", 200).await;
        assert_eq!(deliveries["items"][0]["delivery_id"], delivery_id);
        let delivery = host.get(actor, &delivery_path, 200).await;
        assert_eq!(delivery["content"], REPORT);
        assert_eq!(delivery["content_sha256"], CONTENT_SHA256);
        assert_eq!(delivery["review_status"], "accepted");
        assert_eq!(delivery["verification_status"], "unverified");
        let knowledge = host.get(actor, "/public-lab/knowledge", 200).await;
        assert_eq!(knowledge["items"][0]["entry_id"], "pub-1");
        let entry = host.get(actor, "/public-lab/knowledge/pub-1", 200).await;
        assert_eq!(entry["content"], "visible to all");

        // Private projects stay 404 for anonymous and non-member readers.
        for private_path in ["/beta", "/beta/work", "/beta/deliveries"] {
            assert_eq!(
                host.get(actor, private_path, 404).await["error"],
                "project_resource_not_found"
            );
        }
    }

    // Active unbound pm_web_* cookie reads public projects as anonymous; private stays 404.
    let web_list = send_raw(
        host,
        "Cookie",
        &unbound_cookie,
        Method::GET,
        "",
        &Value::Null,
        200,
    )
    .await;
    assert_eq!(web_list["items"].as_array().unwrap().len(), 1);
    assert_eq!(web_list["items"][0]["project_id"], "public-lab");
    let web_detail = send_raw(
        host,
        "Cookie",
        &unbound_cookie,
        Method::GET,
        "/public-lab",
        &Value::Null,
        200,
    )
    .await;
    assert_eq!(web_detail["visibility"], "public");
    assert!(web_detail.get("members").is_none());
    send_raw(
        host,
        "Cookie",
        &unbound_cookie,
        Method::GET,
        &delivery_path,
        &Value::Null,
        200,
    )
    .await;
    send_raw(
        host,
        "Cookie",
        &unbound_cookie,
        Method::GET,
        "/beta",
        &Value::Null,
        404,
    )
    .await;

    // Verifier-only, Host, pmx_*, unknown bearer, and unknown pm_web_* stay rejected on reads.
    for path in [
        "",
        "/public-lab",
        "/public-lab/work",
        "/public-lab/deliveries",
    ] {
        host.get("Worker", path, 403).await;
        host.get("Host", path, 403).await;
        host.get("Unknown", path, 401).await;
    }
    assert_eq!(
        host.get("Host", "/public-lab?bad=1", 403).await["error"],
        "named_member_required"
    );
    for path in ["", "/public-lab"] {
        send_raw(
            host,
            "Authorization",
            "Bearer pmx_forbidden",
            Method::GET,
            path,
            &Value::Null,
            403,
        )
        .await;
        send_raw(
            host,
            "Cookie",
            &forged_cookie,
            Method::GET,
            path,
            &Value::Null,
            401,
        )
        .await;
    }

    // All 6 writes on the public project are strictly rejected for anonymous,
    // unbound pm_web_*, and non-member callers.
    let rebind = json!({"expected_revision":1,"enabled":false});
    let new_proj = json!({"project_id":"anon-try","title":"No"});
    let new_work = probe("outsider-work");
    let bench_path = "/public-lab/benches/parity-725";
    let claim_path = "/public-lab/work/probe/claim";
    let submit_path = "/public-lab/work/probe/deliveries";
    let review_path = format!("{delivery_path}/review");
    let writes = [
        (Method::POST, "", &new_proj, 403, 403),
        (Method::PUT, bench_path, &rebind, 403, 404),
        (Method::POST, "/public-lab/work", &new_work, 403, 404),
        (Method::POST, claim_path, &claim, 404, 404),
        (Method::POST, submit_path, &report, 404, 404),
        (Method::POST, review_path.as_str(), &accept, 403, 404),
    ];
    for (method, path, body, ada_status, admin_status) in writes {
        host.call("", method.clone(), path, body, 401).await;
        send_raw(
            host,
            "Cookie",
            &unbound_cookie,
            method.clone(),
            path,
            body,
            401,
        )
        .await;
        host.call("Ada", method.clone(), path, body, ada_status)
            .await;
        if !path.is_empty() {
            host.call("Admin", method, path, body, admin_status).await;
        }
    }

    // Planner-only project writes must return 403 before JSON schema validation
    // even when a non-planner supplies an incomplete payload.
    let empty = json!({});
    for (method, path) in [
        (Method::POST, ""),
        (Method::PUT, bench_path),
        (Method::POST, "/public-lab/work"),
        (Method::POST, "/public-lab/knowledge"),
        (Method::POST, review_path.as_str()),
    ] {
        assert_eq!(
            host.call("Ada", method, path, &empty, 403).await["error"],
            "planner role required"
        );
    }
}
