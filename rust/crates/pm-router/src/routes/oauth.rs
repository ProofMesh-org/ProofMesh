use crate::{
    extract::{now_seconds, session_cookie},
    routes::json_response,
    AppState,
};
use axum::{
    body::to_bytes,
    extract::{Path, Request, State},
    http::{header, HeaderValue, StatusCode},
    response::Response,
};
use pm_service::{
    auth::{AuthContext, Credentials, ReadRoute},
    oauth::{self, SCOPES},
};
use serde::Deserialize;
use serde_json::{json, Value};

const LIMIT: usize = 16 * 1024;
fn loopback_host_origin(req: &Request) -> Option<String> {
    let raw = req.headers().get(header::HOST)?.to_str().ok()?.trim();
    let (host, port) = if let Some(rest) = raw.strip_prefix("[::1]") {
        if rest.is_empty() {
            ("[::1]", None)
        } else {
            ("[::1]", Some(rest.strip_prefix(':')?))
        }
    } else if let Some((h, p)) = raw.split_once(':') {
        (h, Some(p))
    } else {
        (raw, None)
    };
    if !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
        return None;
    }
    match port {
        None => Some(format!("http://{host}")),
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            let parsed: u16 = p.parse().ok()?;
            (parsed > 0).then(|| format!("http://{host}:{parsed}"))
        }
        Some(_) => None,
    }
}

pub(super) fn origin(state: &AppState, req: &Request) -> String {
    if let Some(configured) = state
        .web
        .as_ref()
        .map(|w| w.origin().trim())
        .filter(|o| !o.is_empty())
    {
        return configured.trim_end_matches('/').into();
    }
    if let Ok(v) = std::env::var("PROOFMESH_ORIGIN") {
        if !v.trim().is_empty() {
            return v.trim().trim_end_matches('/').into();
        }
    }
    // Without deployment configuration, only echo strict loopback Host authorities over
    // plain HTTP (never trust X-Forwarded-Proto or external Host headers).
    loopback_host_origin(req).unwrap_or_else(|| "http://localhost".into())
}
fn metadata(state: &AppState, req: &Request) -> Value {
    let o = origin(state, req);
    json!({"resource":format!("{o}/mcp"),"authorization_servers":[o],"bearer_methods_supported":["header"],"scopes_supported":SCOPES})
}
pub async fn protected_resource(State(state): State<AppState>, req: Request) -> Response {
    json_response(&metadata(&state, &req))
}
pub async fn authorization_server(State(state): State<AppState>, req: Request) -> Response {
    let o = origin(&state, &req);
    json_response(&json!({
        "issuer":o,
        "authorization_endpoint":format!("{o}/oauth/authorize"),
        "token_endpoint":format!("{o}/oauth/token"),
        "registration_endpoint":format!("{o}/oauth/register"),
        "revocation_endpoint":format!("{o}/oauth/revoke"),
        "response_types_supported":["code"],
        "grant_types_supported":["authorization_code","refresh_token"],
        "code_challenge_methods_supported":["S256"],
        "token_endpoint_auth_methods_supported":["none"],
        "scopes_supported":SCOPES
    }))
}

#[derive(Deserialize)]
struct Register {
    client_name: Option<String>,
    redirect_uris: Vec<String>,
}
pub async fn register(State(state): State<AppState>, req: Request) -> Response {
    if !super::account::allow_attempt(&state, &req) {
        return error(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    }
    let Ok(bytes) = to_bytes(req.into_body(), LIMIT).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    };
    let Ok(v) = serde_json::from_slice::<Register>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_json");
    };
    match state
        .oauth()
        .register(
            v.client_name.unwrap_or_default(),
            v.redirect_uris,
            now_seconds(),
        )
        .await
    {
        Ok(c) => {
            let mut r = json_response(&json!({"client_id":c.client_id,"client_name":c.client_name,
                "redirect_uris":c.redirect_uris,"token_endpoint_auth_method":"none",
                "grant_types":["authorization_code","refresh_token"],"response_types":["code"]}));
            *r.status_mut() = StatusCode::CREATED;
            r
        }
        Err(pm_domain::DomainError::BadRequest(_)) => {
            error(StatusCode::BAD_REQUEST, "invalid_redirect_uri")
        }
        Err(_) => unavailable(),
    }
}

type Params = std::collections::BTreeMap<String, String>;
fn params(bytes: &[u8]) -> Result<Params, Response> {
    let mut map = Params::new();
    for (key, value) in form_urlencoded::parse(bytes) {
        if key == "role" {
            map.entry(key.into_owned())
                .and_modify(|old| {
                    old.push(',');
                    old.push_str(&value)
                })
                .or_insert(value.into_owned());
        } else if map.insert(key.into_owned(), value.into_owned()).is_some() {
            return Err(error(StatusCode::BAD_REQUEST, "invalid_request"));
        }
    }
    Ok(map)
}
async fn form(req: Request) -> Result<Params, Response> {
    let bytes = to_bytes(req.into_body(), LIMIT)
        .await
        .map_err(|_| error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"))?;
    params(&bytes)
}
fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}
fn unavailable() -> Response {
    error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable")
}
async fn web(state: &AppState, headers: &axum::http::HeaderMap) -> Result<AuthContext, Response> {
    let session = session_cookie(headers)
        .ok_or_else(|| error(StatusCode::UNAUTHORIZED, "session_required"))?;
    state
        .service()
        .authorize(
            Credentials::Bearer(session),
            ReadRoute::Health,
            now_seconds(),
        )
        .await
        .map_err(|_| error(StatusCode::UNAUTHORIZED, "session_required"))
}
const FIELDS: [&str; 7] = [
    "client_id",
    "redirect_uri",
    "code_challenge",
    "code_challenge_method",
    "resource",
    "state",
    "scope",
];
fn fields<'a>(m: &'a Params, member: &'a str) -> Vec<&'a str> {
    std::iter::once(member)
        .chain(FIELDS.map(|key| m.get(key).map_or("", String::as_str)))
        .collect()
}
fn permitted(auth: &AuthContext, m: &Params) -> std::collections::BTreeSet<String> {
    let scopes: Vec<_> = m
        .get("scope")
        .into_iter()
        .flat_map(|s| s.split_ascii_whitespace())
        .collect();
    auth.roles
        .iter()
        .filter(|r| {
            let scope_name = if r.as_str() == "draft_verifier" {
                "verifier"
            } else {
                r.as_str()
            };
            oauth::GRANTABLE_ROLES.contains(&r.as_str())
                && SCOPES.contains(&scope_name)
                && (scopes.iter().all(|s| *s == "mcp") || scopes.contains(&scope_name))
        })
        .cloned()
        .collect()
}
fn esc(v: &str) -> String {
    v.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}
pub async fn authorize(State(state): State<AppState>, req: Request) -> Response {
    let m = match params(req.uri().query().unwrap_or_default().as_bytes()) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let get = |k: &str| m.get(k).map_or("", String::as_str);
    if get("response_type") != "code"
        || get("code_challenge_method") != "S256"
        || !oauth::valid_challenge(get("code_challenge"))
    {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if !get("resource").is_empty() && get("resource") != format!("{}/mcp", origin(&state, &req)) {
        return error(StatusCode::BAD_REQUEST, "invalid_target");
    }
    if get("scope")
        .split_ascii_whitespace()
        .any(|s| !SCOPES.contains(&s))
    {
        return error(StatusCode::BAD_REQUEST, "invalid_scope");
    }
    let client = match state.oauth().client(get("client_id")).await {
        Ok(Some(c)) if c.redirect_uris.iter().any(|u| u == get("redirect_uri")) => c,
        Ok(_) => return error(StatusCode::BAD_REQUEST, "invalid_request"),
        Err(_) => return unavailable(),
    };
    let auth = match web(&state, req.headers()).await {
        Ok(a) => a,
        Err(_) => {
            let back = req
                .uri()
                .path_and_query()
                .map_or("/oauth/authorize", |v| v.as_str());
            return redirect(&format!("/auth/github/start?next={}", encode(back)));
        }
    };
    let (Some(member), Some(session)) = (auth.member_id.as_deref(), session_cookie(req.headers()))
    else {
        return error(StatusCode::FORBIDDEN, "member_required");
    };
    let csrf = oauth::consent_token(session, &fields(&m, member), now_seconds());
    let hidden = FIELDS
        .iter()
        .filter_map(|key| {
            m.get(*key)
                .map(|v| format!(r#"<input type=hidden name={key} value="{}">"#, esc(v)))
        })
        .collect::<String>();
    let allowed = permitted(&auth, &m);
    if allowed.is_empty() {
        return error(StatusCode::FORBIDDEN, "no_eligible_role");
    }
    let roles = allowed
        .iter()
        .map(|role| {
            format!(
                r#"<label><input type=checkbox name=role value="{role}" checked>{role}</label>"#
            )
        })
        .collect::<String>();
    let html = format!(
        r#"<!doctype html><meta charset=utf-8><title>ProofMesh authorization</title>
        <h1>Authorize {}</h1><p>Member {}</p><p>Redirect to {}</p>
        <form method=post action="/oauth/authorize">{hidden}
        <input type=hidden name=csrf value="{csrf}">{roles}
        <button>Allow selected roles</button></form>"#,
        esc(&client.client_name),
        esc(member),
        esc(get("redirect_uri"))
    );
    let mut r = Response::new(axum::body::Body::from(html));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
    );
    r
}
fn redirect(loc: &str) -> Response {
    let Ok(value) = HeaderValue::from_str(loc) else {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let mut r = Response::new(axum::body::Body::empty());
    *r.status_mut() = StatusCode::FOUND;
    r.headers_mut().insert(header::LOCATION, value);
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
pub async fn authorize_post(State(state): State<AppState>, req: Request) -> Response {
    let auth = match web(&state, req.headers()).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    let Some(member) = auth.member_id.as_deref() else {
        return error(StatusCode::FORBIDDEN, "member_required");
    };
    let headers = req.headers().clone();
    let Some(session) = session_cookie(&headers) else {
        return error(StatusCode::UNAUTHORIZED, "session_required");
    };
    let m = match form(req).await {
        Ok(v) => v,
        Err(e) => return e,
    };
    let get = |k: &str| m.get(k).map_or("", String::as_str);
    if !oauth::verify_consent(session, &fields(&m, member), now_seconds(), get("csrf")) {
        return error(StatusCode::FORBIDDEN, "invalid_csrf");
    }
    let roles: std::collections::BTreeSet<_> = get("role")
        .split(',')
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect();
    if roles.is_empty() || !roles.is_subset(&permitted(&auth, &m)) {
        return error(StatusCode::FORBIDDEN, "invalid_role");
    }
    let uri = get("redirect_uri");
    let code = match state
        .oauth()
        .issue_code(
            get("client_id"),
            uri,
            get("code_challenge"),
            m.get("resource").filter(|s| !s.is_empty()).cloned(),
            member,
            roles,
            now_seconds(),
        )
        .await
    {
        Ok(code) => code,
        Err(pm_domain::DomainError::Forbidden(_)) => {
            return error(StatusCode::FORBIDDEN, "invalid_role");
        }
        Err(pm_domain::DomainError::BadRequest(_)) => {
            return error(StatusCode::BAD_REQUEST, "invalid_request");
        }
        Err(pm_domain::DomainError::Conflict(_)) => {
            return error(StatusCode::CONFLICT, "conflict");
        }
        Err(_) => return unavailable(),
    };
    let sep = if uri.contains('?') { '&' } else { '?' };
    let mut loc = format!("{uri}{sep}code={code}");
    if let Some(v) = m.get("state") {
        loc.push_str("&state=");
        loc.push_str(&encode(v));
    }
    redirect(&loc)
}

async fn token_body(req: Request) -> Result<std::collections::BTreeMap<String, String>, Response> {
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(';').next().unwrap_or_default().trim() == "application/json");
    if !is_json {
        return form(req).await;
    }
    let bytes = to_bytes(req.into_body(), LIMIT)
        .await
        .map_err(|_| error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_json"))?;
    let Some(object) = value.as_object() else {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_json"));
    };
    Ok(object
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
        .collect())
}
pub async fn token(State(state): State<AppState>, req: Request) -> Response {
    let resource = format!("{}/mcp", origin(&state, &req));
    let m = match token_body(req).await {
        Ok(v) => v,
        Err(e) => return e,
    };
    if m.get("resource").is_some_and(|r| r != &resource) {
        return error(StatusCode::BAD_REQUEST, "invalid_target");
    }
    let now = now_seconds();
    let r = match m.get("grant_type").map(String::as_str) {
        Some("authorization_code") => {
            state
                .oauth()
                .exchange_code(
                    m.get("code").map(String::as_str).unwrap_or(""),
                    m.get("client_id").map(String::as_str).unwrap_or(""),
                    m.get("redirect_uri").map(String::as_str).unwrap_or(""),
                    m.get("code_verifier").map(String::as_str).unwrap_or(""),
                    m.get("resource").map(String::as_str),
                    now,
                )
                .await
        }
        Some("refresh_token") => {
            state
                .oauth()
                .refresh(
                    m.get("refresh_token").map(String::as_str).unwrap_or(""),
                    m.get("client_id").map(String::as_str).unwrap_or(""),
                    now,
                )
                .await
        }
        _ => return error(StatusCode::BAD_REQUEST, "unsupported_grant_type"),
    };
    match r {
        Ok(p) => json_response(
            &json!({"token_type":"Bearer","access_token":p.access_token,"expires_in":p.expires_in,"refresh_token":p.refresh_token,"scope":"mcp"}),
        ),
        Err(pm_domain::DomainError::Unauthorized(_)) => {
            error(StatusCode::BAD_REQUEST, "invalid_grant")
        }
        Err(_) => unavailable(),
    }
}
pub async fn revoke(State(state): State<AppState>, req: Request) -> Response {
    let m = match token_body(req).await {
        Ok(v) => v,
        Err(e) => return e,
    };
    let Some(t) = m.get("token") else {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if state.oauth().revoke(t).await.is_err() {
        return unavailable();
    }
    Response::new(axum::body::Body::empty())
}
pub async fn list_tokens(State(state): State<AppState>, req: Request) -> Response {
    let auth = match web(&state, req.headers()).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    let Some(member) = auth.member_id else {
        return error(StatusCode::FORBIDDEN, "member_required");
    };
    match state.oauth().list_member(&member).await {
        Ok(tokens) => json_response(&json!({"tokens": tokens})),
        Err(_) => unavailable(),
    }
}
pub async fn delete_token(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Request,
) -> Response {
    let auth = match web(&state, req.headers()).await {
        Ok(a) => a,
        Err(e) => return e,
    };
    let Some(member) = auth.member_id else {
        return error(StatusCode::FORBIDDEN, "member_required");
    };
    match state.oauth().revoke_member_grant(&member, &id).await {
        Ok(true) => Response::new(axum::body::Body::empty()),
        Ok(false) => error(StatusCode::NOT_FOUND, "token_not_found"),
        Err(_) => unavailable(),
    }
}
fn error(status: StatusCode, msg: &str) -> Response {
    let mut r = json_response(&json!({"error":msg}));
    *r.status_mut() = status;
    r
}

#[cfg(test)]
mod origin_tests {
    use super::loopback_host_origin;
    use axum::{body::Body, extract::Request, http::header};

    fn req_with_host(host: &str) -> Request {
        Request::builder()
            .uri("/.well-known/oauth-protected-resource")
            .header(header::HOST, host)
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn loopback_origin_echoes_only_strict_loopback_authorities() {
        assert_eq!(
            loopback_host_origin(&req_with_host("127.0.0.1:18080")).as_deref(),
            Some("http://127.0.0.1:18080")
        );
        assert_eq!(
            loopback_host_origin(&req_with_host("[::1]")).as_deref(),
            Some("http://[::1]")
        );
        assert_eq!(
            loopback_host_origin(&req_with_host("[::1]:8000")).as_deref(),
            Some("http://[::1]:8000")
        );
        assert_eq!(
            loopback_host_origin(&req_with_host("[::1].evil.example")),
            None
        );
        assert_eq!(loopback_host_origin(&req_with_host("[::1]garbage")), None);
        assert_eq!(loopback_host_origin(&req_with_host("[::1]:")), None);
        assert_eq!(loopback_host_origin(&req_with_host("[::1]:0")), None);
        assert_eq!(
            loopback_host_origin(&req_with_host("localhost:8080")).as_deref(),
            Some("http://localhost:8080")
        );
        assert_eq!(
            loopback_host_origin(&req_with_host("evil.example:443")),
            None
        );
        assert_eq!(
            loopback_host_origin(&req_with_host("127.0.0.1.evil.example")),
            None
        );
        assert_eq!(loopback_host_origin(&req_with_host("127.0.0.1:0")), None);
    }

    #[test]
    fn permitted_maps_draft_verifier_scope_without_escalating() {
        use super::{permitted, Params};
        use pm_service::auth::AuthContext;
        use std::collections::BTreeSet;

        let auth = AuthContext {
            member_id: Some("Ada".into()),
            roles: BTreeSet::from(["prover".into(), "draft_verifier".into(), "admin".into()]),
            ..Default::default()
        };
        let with_scope = |scope: &str| {
            let mut m = Params::new();
            m.insert("scope".into(), scope.into());
            permitted(&auth, &m)
        };
        assert_eq!(
            with_scope("mcp"),
            BTreeSet::from(["draft_verifier".into(), "prover".into()])
        );
        assert_eq!(
            with_scope("verifier"),
            BTreeSet::from(["draft_verifier".into()])
        );
        assert!(with_scope("trusted_verifier").is_empty());
    }
}
