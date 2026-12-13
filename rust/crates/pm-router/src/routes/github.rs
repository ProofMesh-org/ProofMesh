//! Native browser login endpoints.
use crate::{
    extract::{cookie_value, credentials, now_seconds, parse_pairs, valid_session_cookie},
    ApiError, AppState,
};
use axum::{
    extract::{Request, State},
    http::{header, HeaderValue, StatusCode},
    response::Response,
};
use pm_domain::{format_github_web_cookie, GITHUB_FLOW_TTL_SECS, GITHUB_SESSION_TTL_SECS};
use pm_service::{account::web::WebFlow, auth::Credentials};
use serde_json::json;

const STATE: &str = "__Host-proofmesh_state";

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
    if !super::auth::read_body_json(req).await?.is_object() {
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

pub(super) fn same_origin(state: &AppState, req: &Request) -> Result<(), ApiError> {
    let mut origins = req.headers().get_all(header::ORIGIN).iter();
    let origin = origins.next();
    if origins.next().is_some()
        || origin.is_some_and(|h| state.web.as_ref().is_none_or(|flow| h != flow.origin()))
        || (origin.is_none() && req.headers().contains_key(header::COOKIE))
    {
        return Err(ApiError::forbidden("same-origin request required"));
    }
    Ok(())
}
