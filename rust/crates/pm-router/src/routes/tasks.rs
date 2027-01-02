//! `GET /api/tasks` — authenticated task catalogue.
//!
//! Credentials are checked before the query string is parsed so anonymous
//! callers get `401` even with a malformed query, matching the Python Host.

use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse, Response};
use pm_domain::{DomainError, TaskNoteQuery, TaskQuery, TaskTreeQuery};
use pm_service::auth::ReadRoute;

use crate::error::ApiError;
use crate::extract::{credentials, now_seconds, parse_pairs, query_value};
use crate::traffic::Query;
use crate::AppState;

/// Quote only after authorization and successful task lookup.
pub(super) async fn add_reward_quotes(
    state: &AppState,
    auth: &pm_service::auth::AuthContext,
    payload: &mut serde_json::Value,
    now: f64,
) -> bool {
    if auth.member_id.is_none() {
        return false;
    }
    if let Some(runtime) = state.points() {
        if runtime.mode().await.as_str() == "microservice" {
            let attached =
                pm_service::reward_quotes::attach_point_quotes(runtime, auth, payload, now, false)
                    .await;
            if attached && payload.get("node_id").is_none() {
                let root_quote = payload.pointer("/root/reward_quote").or_else(|| {
                    payload
                        .get("nodes")?
                        .as_array()?
                        .iter()
                        .find(|node| {
                            node.get("parent_node_id")
                                .is_some_and(serde_json::Value::is_null)
                        })?
                        .get("reward_quote")
                });
                if let Some(quote) = root_quote.cloned() {
                    payload["reward_quote"] = quote;
                }
            }
            return attached;
        }
    }
    false
}

pub async fn handler(State(state): State<AppState>, request: Request) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Tasks, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    // A standalone view only. Reject duplicate or mixed filters in the strict parser.
    let switcher =
        matches!(pairs.as_slice(), [(key, value)] if key == "view" && value == "switcher");
    let catalog = if pairs.iter().any(|(k, v)| k == "view" && v == "catalog") {
        match pm_domain::CatalogQuery::parse(&pairs) {
            Ok(query) => Some(query),
            Err(error) => return ApiError::from(error).into_response(),
        }
    } else {
        None
    };
    let query = if let Some(page) = &catalog {
        page.flags
    } else if switcher {
        TaskQuery::default()
    } else {
        match TaskQuery::parse(
            pairs
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        ) {
            Ok(query) => query,
            Err(error) => return ApiError::from(error).into_response(),
        }
    };
    if query.managed_only && !auth.planner() {
        return ApiError::from(pm_domain::DomainError::Forbidden(
            "planner role required".into(),
        ))
        .into_response();
    }
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::TASKS)
    {
        return response;
    }
    let result = if let Some(page) = catalog {
        state.service().task_catalog(&auth, now, page).await
    } else if switcher {
        state
            .service()
            .task_switcher(&auth, now)
            .await
            .map(serde_json::Value::Array)
    } else {
        state
            .service()
            .list_tasks(&auth, now, query)
            .await
            .map(serde_json::Value::Array)
    };
    match result {
        Ok(mut tasks) => {
            if !switcher {
                add_reward_quotes(&state, &auth, &mut tasks, now).await;
            }
            state.traffic.apply(
                request.method(),
                &auth,
                Query::TASKS,
                catalog_response(&tasks, &auth, &request),
            )
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}

// Include the decoded identity and the entire request target, even for identical
// or empty pages. Serialize the body once and keep the private prefix off the wire.
pub(super) fn catalog_response(
    payload: &serde_json::Value,
    auth: &pm_service::auth::AuthContext,
    request: &Request,
) -> Response {
    let scope = serde_json::json!([
        request.uri().path_and_query().map(|p| p.as_str()),
        auth.member_id,
        auth.roles,
        auth.primary_role,
        auth.agent_id,
        auth.pat_id.is_some(),
        auth.trusted_verifier,
        auth.instance_enabled
    ]);
    let mut bytes = scope.to_string().into_bytes();
    let start = bytes.len();
    if serde_json::to_writer(&mut bytes, payload).is_err() {
        return ApiError::internal("serialize_payload").into_response();
    }
    let etag = crate::weak_etag(&bytes);
    if super::etag_matches_headers(request.headers(), &etag) {
        return super::not_modified(&etag);
    }
    let mut response = super::json_bytes(axum::body::Bytes::from(bytes).slice(start..));
    super::insert_validator_headers(&mut response, &etag);
    response
}

pub async fn tree(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    tree_read(state, task_id, request, TaskTreeQuery::overview).await
}

pub async fn nodes(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    tree_read(state, task_id, request, TaskTreeQuery::nodes).await
}

pub async fn node_path(
    State(state): State<AppState>,
    Path((task_id, node_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    tree_read(state, task_id, request, |pairs| {
        TaskTreeQuery::path(node_id, pairs)
    })
    .await
}

// As with the task catalogue, authenticate before validating any query.
async fn tree_read(
    state: AppState,
    task_id: String,
    request: Request,
    parse: impl FnOnce(&[(String, String)]) -> Result<TaskTreeQuery, DomainError>,
) -> Response {
    let now = now_seconds();
    let auth = match state
        .service()
        .authorize(credentials(request.headers()), ReadRoute::Tasks, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    if task_id.len() > 512 || task_id.contains('\0') {
        return ApiError::bad_request("invalid task_id").into_response();
    }
    let query = match parse(&pairs) {
        Ok(query) => query,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let cost = match &query {
        TaskTreeQuery::Path { .. } => Query::TREE_PAGE,
        TaskTreeQuery::Nodes(page) if page.parent_node_id.is_some() => Query::TREE_PAGE,
        _ => Query::TASK,
    };
    if let Some(response) = state.traffic.preflight(request.method(), &auth, cost) {
        return response;
    }
    match state
        .service()
        .task_tree(&auth, now, &task_id, &query)
        .await
    {
        Ok(mut payload) => {
            if !matches!(query, TaskTreeQuery::Editor) {
                add_reward_quotes(&state, &auth, &mut payload, now).await;
            }
            state.traffic.apply(
                request.method(),
                &auth,
                cost,
                super::validated_json_response(&payload, request.headers()),
            )
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}

pub async fn node_detail(
    State(state): State<AppState>,
    Path((task_id, node_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let auth = match state
        .service()
        .authorize(
            credentials(request.headers()),
            ReadRoute::Tasks,
            now_seconds(),
        )
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::TASK)
    {
        return response;
    }
    match state.service().node_detail(&auth, &task_id, &node_id).await {
        Ok(mut payload) => {
            add_reward_quotes(&state, &auth, &mut payload, now_seconds()).await;
            state.traffic.apply(
                request.method(),
                &auth,
                Query::TASK,
                super::validated_json_response(&payload, request.headers()),
            )
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// `GET /api/tasks/{task_id}` — single task overview.
pub async fn overview(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Tasks, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let include_proofs = match query_value(&pairs, "include_proofs") {
        None | Some("0" | "false") => false,
        Some("1" | "true") => true,
        _ => {
            return ApiError::bad_request("include_proofs must be 0, 1, false or true")
                .into_response()
        }
    };
    if let Some(response) = state
        .traffic
        .preflight(request.method(), &auth, Query::TASK)
    {
        return response;
    }
    match state
        .service()
        .task_overview_with_options(&auth, now, &task_id, include_proofs)
        .await
    {
        Ok(mut payload) => {
            let _ = add_reward_quotes(&state, &auth, &mut payload, now).await;
            // Keep summary and full validators distinct even when a task has no
            // pruned nodes and the caller cannot see merged source fields.
            state.traffic.apply(
                request.method(),
                &auth,
                Query::TASK,
                overview_response(&payload, include_proofs, request.headers()),
            )
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}

/// Single-pass validator + JSON body serializer for `GET /api/tasks/{task_id}`.
/// Avoids cloning and double-serializing multi-megabyte task trees while
/// excluding volatile `server_time` from the weak ETag and partitioning
/// `include_proofs=0` vs `include_proofs=1`.
fn overview_response(
    payload: &serde_json::Value,
    include_proofs: bool,
    headers: &axum::http::HeaderMap,
) -> Response {
    let Some(map) = payload.as_object() else {
        return ApiError::internal("serialize_payload").into_response();
    };
    let prefix: &[u8] = if include_proofs {
        b"task_view_include_proofs=1\0"
    } else {
        b"task_view_include_proofs=0\0"
    };
    let mut bytes = Vec::with_capacity(prefix.len() + 256);
    bytes.extend_from_slice(prefix);
    let start = bytes.len();
    bytes.push(b'{');
    let mut wrote_any = false;
    for (key, value) in map {
        if key == "server_time" {
            continue;
        }
        if wrote_any {
            bytes.push(b',');
        }
        if serde_json::to_writer(&mut bytes, key).is_err() {
            return ApiError::internal("serialize_payload").into_response();
        }
        bytes.push(b':');
        if serde_json::to_writer(&mut bytes, value).is_err() {
            return ApiError::internal("serialize_payload").into_response();
        }
        wrote_any = true;
    }
    bytes.push(b'}');
    let etag = crate::weak_etag(&bytes);
    if super::etag_matches_headers(headers, &etag) {
        return super::not_modified(&etag);
    }
    if let Some(server_time) = map.get("server_time") {
        bytes.pop();
        if wrote_any {
            bytes.push(b',');
        }
        bytes.extend_from_slice(b"\"server_time\":");
        if serde_json::to_writer(&mut bytes, server_time).is_err() {
            return ApiError::internal("serialize_payload").into_response();
        }
        bytes.push(b'}');
    }
    let mut response = super::json_bytes(axum::body::Bytes::from(bytes).slice(start..));
    super::insert_validator_headers(&mut response, &etag);
    response
}

/// `GET /api/tasks/{task_id}/notes` — task note feed (#416 E).
///
/// Retired contract: the participant role gate lives in `ReadRoute::Tasks`
/// (prover/planner/admin); query bounds are validated by `TaskNoteQuery`.
pub async fn notes(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    request: Request,
) -> Response {
    let now = now_seconds();
    let credential = credentials(request.headers());
    let auth = match state
        .service()
        .authorize(credential, ReadRoute::Tasks, now)
        .await
    {
        Ok(auth) => auth,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let pairs = match parse_pairs(request.uri()) {
        Ok(pairs) => pairs,
        Err(error) => return error.into_response(),
    };
    let query = match TaskNoteQuery::parse(
        pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    ) {
        Ok(query) => query,
        Err(error) => return ApiError::from(error).into_response(),
    };
    match state
        .service()
        .task_notes(&auth, now, &task_id, &query)
        .await
    {
        Ok(payload) => super::validated_json_response(&payload, request.headers()),
        Err(error) => ApiError::from(error).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::overview_response;
    use axum::body::to_bytes;
    use axum::http::{header, HeaderMap, StatusCode};
    use serde_json::{json, Value};

    #[tokio::test]
    async fn overview_response_single_pass_ignores_server_time_and_partitions_proofs() {
        let p1 = json!({"task_id": "T-1", "nodes": [{"node_id": "n1"}], "server_time": 100.0});
        let p2 = json!({"task_id": "T-1", "nodes": [{"node_id": "n1"}], "server_time": 250.5});

        let r_summary = overview_response(&p1, false, &HeaderMap::new());
        assert_eq!(r_summary.status(), StatusCode::OK);
        let etag_summary = r_summary.headers()[header::ETAG]
            .to_str()
            .unwrap()
            .to_owned();
        let body_bytes = to_bytes(r_summary.into_body(), usize::MAX).await.unwrap();
        let parsed: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(parsed, p1);

        let r_full = overview_response(&p1, true, &HeaderMap::new());
        let etag_full = r_full.headers()[header::ETAG].to_str().unwrap().to_owned();
        assert_ne!(etag_summary, etag_full);

        let mut cond = HeaderMap::new();
        cond.insert(header::IF_NONE_MATCH, etag_summary.parse().unwrap());
        let r_304 = overview_response(&p2, false, &cond);
        assert_eq!(r_304.status(), StatusCode::NOT_MODIFIED);
        let r_mismatch = overview_response(&p2, true, &cond);
        assert_eq!(r_mismatch.status(), StatusCode::OK);

        let only_st = json!({"server_time": 42.0});
        let r_only = overview_response(&only_st, false, &HeaderMap::new());
        let only_bytes = to_bytes(r_only.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&only_bytes).unwrap(),
            only_st
        );
    }
}
