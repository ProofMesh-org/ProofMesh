fn runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: true,
        endpoints: RuntimeEndpoints::default(),
    }
}

fn state() -> AppState {
    let service: Arc<dyn ReadService> = Arc::new(StubService {
        runtime_result: Ok(runtime_info()),
        live_error: None,
    });
    AppState::new(service)
}

fn state_with(routes: &[RouteGroup]) -> AppState {
    state().with_routes(routes.iter().copied().collect())
}

fn request(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request")
}

fn request_with_token(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request")
}

fn post_json(uri: &str, token: Option<&str>, payload: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    builder
        .body(Body::from(payload.to_string()))
        .expect("json request")
}

/// A syntactically valid `__Host-proofmesh_session` value for `role`;
/// the stub maps it to the same auth context as the matching bearer.
fn session_cookie_for(role: &str) -> String {
    format!("pm_web_{role}{}", "0".repeat(43 - role.len()))
}

async fn call(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, headers, body.to_vec())
}

fn json(body: &[u8]) -> Value {
    serde_json::from_slice(body).expect("json payload")
}

fn header_text(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .map(|value| value.to_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

fn assert_weak_etag(etag: &str) {
    assert!(etag.starts_with("W/\""), "unexpected etag: {etag}");
    assert!(etag.ends_with('"'), "unexpected etag: {etag}");
    assert!(
        !etag.contains('\r') && !etag.contains('\n'),
        "etag has CRLF"
    );
    assert!(etag.len() > 4, "etag too short: {etag}");
}

fn assert_security_headers(headers: &HeaderMap) {
    assert_eq!(header_text(headers, "x-content-type-options"), "nosniff");
    assert_eq!(header_text(headers, "referrer-policy"), "no-referrer");
    assert_eq!(header_text(headers, "x-frame-options"), "DENY");
    assert!(!header_text(headers, "x-request-id").is_empty());
}
