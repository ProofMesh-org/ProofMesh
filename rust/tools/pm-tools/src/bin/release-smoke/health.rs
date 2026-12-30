use super::MAX_JSON;
use reqwest::{redirect::Policy, Client, StatusCode, Url};
use serde_json::Value;
use std::time::Duration;

pub(super) fn target(raw: &str) -> Result<Url, String> {
    const BAD: &str =
        "Host base URL must be HTTPS (or loopback HTTP) without user info, query, or fragment";
    let (_, rest) = raw.split_once("://").ok_or(BAD)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err(BAD.into());
    }
    let url = Url::parse(raw).map_err(|_| BAD)?;
    if url.query().is_some() || url.fragment().is_some() || url.host().is_none() {
        return Err(BAD.into());
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" => {
            let host = authority
                .strip_prefix("[::1]")
                .map(|_| "::1")
                .unwrap_or_else(|| authority.split(':').next().unwrap_or_default());
            if host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "::1") {
                Ok(url)
            } else {
                Err(BAD.into())
            }
        }
        _ => Err(BAD.into()),
    }
}

async fn read_json_response(
    mut response: reqwest::Response,
    failed: &'static str,
) -> Result<Value, String> {
    if response.status() != StatusCode::OK {
        return Err(failed.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| failed)? {
        if bytes.len() + chunk.len() > MAX_JSON {
            return Err(failed.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| failed.into())
}

pub(super) fn validate_health_report(report: &Value) -> Result<(), String> {
    const FAILED: &str = "authenticated pm-host health check failed";
    if report["ok"].as_bool() != Some(true) {
        return Err(FAILED.into());
    }
    if report["version"]
        .as_str()
        .is_none_or(|v| v.trim().is_empty())
    {
        return Err("missing Host version".into());
    }
    if report["api_mode"]
        .as_str()
        .is_none_or(|v| v.trim().is_empty())
        || report["database_backend"]
            .as_str()
            .is_none_or(|v| v.trim().is_empty())
    {
        return Err(FAILED.into());
    }
    Ok(())
}

pub(super) async fn health(url: &Url, token: &str) -> Result<(), String> {
    const FAILED: &str = "authenticated pm-host health check failed";
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(|_| FAILED)?;
    let endpoint = format!("{}/api/health", url.as_str().trim_end_matches('/'));
    let response = client
        .get(endpoint)
        .header("Accept", "application/json")
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| FAILED)?;
    let report = read_json_response(response, FAILED).await?;
    validate_health_report(&report)
}

pub(super) async fn verifier_health(url: &Url) -> Result<(), String> {
    const FAILED: &str = "independent verifier /healthz check failed";
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(|_| FAILED)?;
    let endpoint = format!("{}/healthz", url.as_str().trim_end_matches('/'));
    let response = client
        .get(endpoint)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|_| FAILED)?;
    let report = read_json_response(response, FAILED).await?;
    if report["ok"].as_bool() != Some(true) {
        return Err(FAILED.into());
    }
    Ok(())
}
