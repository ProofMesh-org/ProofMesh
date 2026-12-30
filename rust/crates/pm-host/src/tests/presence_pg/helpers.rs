pub(super) fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

pub(super) async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(tok) = bearer {
        b = b.header("authorization", format!("Bearer {tok}"));
    }
    for (k, v) in extra_headers {
        b = b.header(*k, *v);
    }
    let bytes = match &body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            serde_json::to_vec(v).unwrap()
        }
        None => Vec::new(),
    };
    let resp = router
        .clone()
        .oneshot(b.body(Body::from(bytes)).unwrap())
        .await
        .expect("router response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    let value = if raw.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw).unwrap_or(Value::String(String::from_utf8_lossy(&raw).into()))
    };
    (status, headers, value)
}

pub(super) async fn mcp(
    router: &Router,
    token: &str,
    method: &str,
    params: Value,
) -> (StatusCode, Value) {
    let (status, _, body) = send(
        router,
        "POST",
        "/mcp",
        Some(token),
        Some(json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})),
        &[],
    )
    .await;
    (status, body)
}

async fn table_fingerprints(
    pool: &PgPoolHandle,
) -> (
    Vec<(String, f64, String)>,
    Vec<(i64, String)>,
    Vec<(String, String, Option<f64>, i32)>,
) {
    let mp = sqlx::query(
        "SELECT member_key, last_seen_at, last_action FROM member_presence ORDER BY member_key",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|r| (r.get(0), r.get(1), r.get(2)))
    .collect();
    let receipts =
        sqlx::query("SELECT notice_id, member FROM global_receipts ORDER BY notice_id, member")
            .fetch_all(pool.pool())
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
    let leases = sqlx::query(
        "SELECT node_id, status, lease_expires_at, lease_epoch FROM nodes ORDER BY node_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
    .collect();
    (mp, receipts, leases)
}

fn member_row<'a>(snap: &'a Value, member: &str) -> Option<&'a Value> {
    snap["online"]["provers"]["members"]
        .as_array()?
        .iter()
        .find(|m| m["member"].as_str() == Some(member))
}
