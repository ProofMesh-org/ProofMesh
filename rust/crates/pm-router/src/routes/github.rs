//! Native GitHub Web login, account snapshot, and admin GitHub membership endpoints.
use crate::{
    extract::{cookie_value, credentials, now_seconds, parse_pairs, valid_session_cookie},
    ApiError, AppState,
};
use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, HeaderValue, StatusCode},
    response::Response,
};
use pm_domain::{format_github_web_cookie, GITHUB_FLOW_TTL_SECS, GITHUB_SESSION_TTL_SECS};
use pm_service::{account::web::WebFlow, auth::Credentials};
use serde_json::{json, Value};

const STATE: &str = "__Host-proofmesh_state";
const AUTH_JSON_LIMIT: usize = 16 * 1024;

fn service(state: &AppState) -> Result<&dyn WebFlow, ApiError> {
    state
        .web
        .as_deref()
        .ok_or_else(|| ApiError::not_found("GitHub login is disabled"))
}

fn token(req: &Request) -> Option<&str> {
    match credentials(req.headers()) {
        Credentials::Bearer(t) if valid_session_cookie(t) => Some(t),
        _ => None,
    }
}

fn session_token(req: &Request) -> String {
    match credentials(req.headers()) {
        Credentials::Bearer(t) => t.to_owned(),
        _ => String::new(),
    }
}

async fn read_body_json(request: Request) -> Result<Value, ApiError> {
    let bytes = to_bytes(request.into_body(), AUTH_JSON_LIMIT)
        .await
        .map_err(|_| ApiError::payload_too_large("payload_too_large"))?;
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("invalid_json"))
}

fn param<'a>(pairs: &'a [(String, String)], name: &str) -> Result<Option<&'a str>, ApiError> {
    let mut values = pairs.iter().filter(|(k, _)| k == name);
    let first = values.next();
    if values.next().is_some() {
        return Err(ApiError::bad_request("duplicate parameter"));
    }
    Ok(first.map(|(_, v)| v.as_str()))
}

fn state_cookie(value: &str, age: i64) -> HeaderValue {
    format!("{STATE}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={age}")
        .parse()
        .unwrap()
}

fn redirect(location: &str) -> Result<Response, ApiError> {
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(axum::body::Body::empty())
        .map_err(|_| ApiError::bad_request("invalid redirect"))
}

pub async fn start(State(state): State<AppState>, req: Request) -> Result<Response, ApiError> {
    let flow = service(&state)?;
    let pairs = parse_pairs(req.uri())?;
    let next = param(&pairs, "next")?.unwrap_or("/");
    if !super::account::allow_attempt(&state, &req) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many login attempts",
        ));
    }
    let (nonce, url) = flow.start(next, now_seconds()).await?;
    let mut r = redirect(&url)?;
    r.headers_mut().insert(
        header::SET_COOKIE,
        state_cookie(&nonce, GITHUB_FLOW_TTL_SECS as i64),
    );
    Ok(r)
}

pub async fn callback(State(state): State<AppState>, req: Request) -> Result<Response, ApiError> {
    let flow = service(&state)?;
    let pairs = parse_pairs(req.uri())?;
    let (bearer, next) = flow
        .finish(
            param(&pairs, "state")?.unwrap_or_default(),
            cookie_value(req.headers(), STATE).unwrap_or_default(),
            param(&pairs, "code")?.unwrap_or_default(),
            now_seconds(),
        )
        .await?;
    let mut r = redirect(&next)?;
    r.headers_mut().append(
        header::SET_COOKIE,
        format_github_web_cookie(&bearer, GITHUB_SESSION_TTL_SECS as i64)
            .parse()
            .unwrap(),
    );
    r.headers_mut()
        .append(header::SET_COOKIE, state_cookie("", 0));
    Ok(r)
}

pub async fn session(State(state): State<AppState>, req: Request) -> Result<Response, ApiError> {
    let flow = service(&state)?;
    let current = match token(&req) {
        Some(t) => flow.session(t, now_seconds()).await?,
        None => None,
    };
    let (login, bound) = current.unzip();
    Ok(super::json_response(
        &json!({"login":login,"bound":bound.unwrap_or(false)}),
    ))
}

pub async fn logout(State(state): State<AppState>, req: Request) -> Result<Response, ApiError> {
    let flow = service(&state)?;
    same_origin(&state, &req)?;
    let bearer = token(&req).map(str::to_owned);
    if !read_body_json(req).await?.is_object() {
        return Err(ApiError::bad_request("expected JSON object"));
    }
    if let Some(t) = bearer {
        flow.logout(&t).await?;
    }
    let mut r = super::json_response(&json!({"ok":true}));
    r.headers_mut().insert(
        header::SET_COOKIE,
        format_github_web_cookie("", 0).parse().unwrap(),
    );
    Ok(r)
}

pub async fn account(State(state): State<AppState>, req: Request) -> Result<Response, ApiError> {
    let _ = service(&state)?;
    same_origin(&state, &req)?;
    if !super::account::allow_attempt(&state, &req) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many account requests; try again later",
        ));
    }
    let bearer = session_token(&req);
    let body = super::account::read_json_body(req, 4096).await?;
    let account = state
        .account_service()
        .github_account(&bearer, body, now_seconds())
        .await?;
    Ok(super::json_response(&json!(account)))
}

pub async fn manage(State(state): State<AppState>, req: Request) -> Result<Response, ApiError> {
    same_origin(&state, &req)?;
    let now = now_seconds();
    let admin = super::account::authorize_admin(&state, req.headers(), now).await?;
    let _ = service(&state)?;
    let body = super::account::read_json_body(req, 4096).await?;
    let result = state
        .account_service()
        .manage_github(&admin, body, now)
        .await?;
    Ok(super::json_response(&result))
}

fn origin_matches_host_header(
    origin: &axum::http::HeaderValue,
    headers: &axum::http::HeaderMap,
) -> bool {
    let Ok(origin_str) = origin.to_str() else {
        return false;
    };
    let Some(rest) = origin_str
        .strip_prefix("https://")
        .or_else(|| origin_str.strip_prefix("http://"))
    else {
        return false;
    };
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        return false;
    }
    let Some(host_str) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    rest.eq_ignore_ascii_case(host_str.trim())
}

fn check_same_origin_headers(
    web_origin: Option<&str>,
    headers: &axum::http::HeaderMap,
) -> Result<(), ApiError> {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let origin = origins.next();
    if origins.next().is_some() || (origin.is_none() && headers.contains_key(header::COOKIE)) {
        return Err(ApiError::forbidden("same-origin request required"));
    }
    if let Some(origin_header) = origin {
        let allowed = match web_origin {
            Some(expected) => origin_header == expected,
            None => {
                !headers.contains_key(header::COOKIE)
                    && origin_matches_host_header(origin_header, headers)
            }
        };
        if !allowed {
            return Err(ApiError::forbidden("same-origin request required"));
        }
    }
    Ok(())
}

pub(super) fn same_origin_headers(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<(), ApiError> {
    check_same_origin_headers(state.web.as_ref().map(|flow| flow.origin()), headers)
}

pub(super) fn same_origin(state: &AppState, req: &Request) -> Result<(), ApiError> {
    same_origin_headers(state, req.headers())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StartDevice {
    roles: Vec<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PollDevice {
    device_code: String,
}

pub async fn device_start(
    State(state): State<AppState>,
    req: Request,
) -> Result<Response, ApiError> {
    let flow = service(&state)?;
    same_origin(&state, &req)?;
    if !super::account::allow_attempt(&state, &req) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many device requests",
        ));
    }
    let input: StartDevice = super::account::read_json_body(req, 4096).await?;
    let reply = flow.device_start(input.roles, now_seconds()).await?;
    Ok(super::json_response(&reply))
}

pub async fn device_poll(
    State(state): State<AppState>,
    req: Request,
) -> Result<Response, ApiError> {
    let flow = service(&state)?;
    same_origin(&state, &req)?;
    let input: PollDevice = super::account::read_json_body(req, 4096).await?;
    let reply = flow.device_poll(input.device_code, now_seconds()).await?;
    Ok(super::json_response(&reply))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn origin_matches_host_header_accepts_same_host_and_rejects_cross_origin() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("mesh.example:8443"));
        assert!(origin_matches_host_header(
            &HeaderValue::from_static("https://mesh.example:8443"),
            &headers
        ));
        assert!(origin_matches_host_header(
            &HeaderValue::from_static("http://MESH.EXAMPLE:8443"),
            &headers
        ));
        assert!(!origin_matches_host_header(
            &HeaderValue::from_static("https://evil.example"),
            &headers
        ));
        assert!(!origin_matches_host_header(
            &HeaderValue::from_static("https://mesh.example:8443/path"),
            &headers
        ));
        assert!(!origin_matches_host_header(
            &HeaderValue::from_static("null"),
            &headers
        ));
    }

    #[test]
    fn same_origin_headers_enforces_cookie_origin_and_allows_bearer_without_origin() {
        let expected = "https://mesh.example";

        let mut bearer_headers = axum::http::HeaderMap::new();
        bearer_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer pmt_test"),
        );
        assert!(check_same_origin_headers(Some(expected), &bearer_headers).is_ok());

        let mut cookie_no_origin = axum::http::HeaderMap::new();
        cookie_no_origin.insert(
            header::COOKIE,
            HeaderValue::from_static("__Host-proofmesh_session=pm_web_test"),
        );
        assert!(check_same_origin_headers(Some(expected), &cookie_no_origin).is_err());

        let mut cookie_same_origin = cookie_no_origin.clone();
        cookie_same_origin.insert(header::ORIGIN, HeaderValue::from_static(expected));
        assert!(check_same_origin_headers(Some(expected), &cookie_same_origin).is_ok());

        let mut cookie_cross_origin = cookie_no_origin;
        cookie_cross_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(check_same_origin_headers(Some(expected), &cookie_cross_origin).is_err());
    }
}
