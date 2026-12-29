//! Receive a finalized window from the local verifier coordinator. The same
//! roster and stable keys make retries safe after a partial network failure.

use super::{account::read_json_body, json_response};
use crate::extract::{bearer_token, direct_loopback};
use crate::{ApiError, AppState};
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    window_start: String,
    workers: Vec<Value>,
}

impl Window {
    fn valid(&self) -> bool {
        let mut seen = HashSet::new();
        !self.window_start.is_empty()
            && self.window_start.len() <= 40
            && (1..=2000).contains(&self.workers.len())
            && self.workers.iter().all(|worker| {
                ["worker_id", "user_id", "member_login"]
                    .iter()
                    .all(|field| {
                        worker[*field].as_str().is_some_and(|s| {
                            !s.trim().is_empty() && s.trim() == s && s.len() <= 256
                        })
                    })
                    && seen.insert(worker["worker_id"].as_str().unwrap())
            })
    }

    fn claim(&self, worker: &Value) -> Value {
        let id = worker["worker_id"].as_str().expect("validated worker id");
        json!({
            "idempotency_key": format!("pmev:win:{}:{}", self.window_start, id),
            "user_id": worker["user_id"],
            "member_login": worker["member_login"],
            "claim_type": "VERIFIER_UPTIME_30M",
            "target_key": format!("uptime:{}:{}", id, self.window_start),
            "evidence": {
                "window_start": self.window_start,
                "worker_id": id,
                "workers": self.workers,
            }
        })
    }
}

pub async fn settle_window(State(state): State<AppState>, request: Request) -> Response {
    let Some(runtime) = state.points() else {
        return crate::route_not_taken_over();
    };
    let Some(expected) = runtime.pmev_token() else {
        return crate::route_not_taken_over();
    };
    if !direct_loopback(request.extensions(), request.headers()) {
        return ApiError::forbidden("direct loopback peer required").into_response();
    }
    let token = bearer_token(request.headers()).unwrap_or_default();
    if !pm_service::account::constant_time_eq(expected, token) {
        return ApiError::unauthorized("invalid_settlement_token").into_response();
    }
    let window: Window = match read_json_body(request, 1024 * 1024).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if !window.valid() {
        return ApiError::bad_request("invalid_window").into_response();
    }
    let Some(client) = runtime.active_client().await else {
        return ApiError::conflict("points_settlement_inactive").into_response();
    };
    let mut results = Vec::with_capacity(window.workers.len());
    for worker in &window.workers {
        let Some(result) = client.claim(&window.claim(worker)).await else {
            return ApiError::service_unavailable("retry_same_window").into_response();
        };
        results.push(result);
    }
    json_response(&json!({ "results": results }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeatable_claim_has_one_identity_and_complete_roster() {
        let mut window = Window {
            window_start: "2026-12-30T00:00:00Z".into(),
            workers: vec![
                json!({"worker_id":"w1", "user_id":"u", "member_login":"member"}),
                json!({"worker_id":"w2", "user_id":"v", "member_login":"peer"}),
            ],
        };
        assert!(window.valid());
        let first = window.claim(&window.workers[0]);
        assert_eq!(first, window.claim(&window.workers[0]));
        assert_eq!(first["evidence"]["workers"], json!(window.workers));
        assert_eq!(first["claim_type"], "VERIFIER_UPTIME_30M");
        assert_ne!(
            first["idempotency_key"],
            window.claim(&window.workers[1])["idempotency_key"]
        );
        window.workers.push(window.workers[0].clone());
        assert!(!window.valid());
    }
}
