//! #725 B-batch E1 (#826, #833): HTTP contract tests for `/api/research/closeout/*`.

use super::*;
use pm_domain::research_closeout::{
    delivery_blocker_reason, direction_sha256, normalize_direction, normalize_event_ids,
    same_receipt_content, CloseoutDeliveryAuthorityCheck, CloseoutDeliveryBlockerQuery,
    CloseoutDeliveryEventRecord, CloseoutDeliveryPage, CloseoutDeliveryRecord,
    RecordCloseoutDeliveryOutcome, DELIVERY_BLOCKING_STATUSES,
};
use pm_service::research_closeout::{
    DataError, ResearchCloseoutRepository, ResearchCloseoutService,
};
use pm_service::research_projects::ResearchProjectCatalog;
use std::sync::Mutex;

#[derive(Default)]
struct InMemCloseout {
    deliveries: Mutex<Vec<CloseoutDeliveryRecord>>,
    events: Mutex<Vec<CloseoutDeliveryEventRecord>>,
}

#[async_trait::async_trait]
impl ResearchCloseoutRepository for InMemCloseout {
    async fn record_closeout_delivery(
        &self,
        record: &CloseoutDeliveryRecord,
        submit_event: &CloseoutDeliveryEventRecord,
        check: &CloseoutDeliveryAuthorityCheck,
    ) -> Result<RecordCloseoutDeliveryOutcome, DataError> {
        let mut deliveries = self.deliveries.lock().unwrap();
        let mut canonical = record.clone();
        canonical.direction = normalize_direction(&record.direction);
        canonical.direction_sha256 = direction_sha256(&canonical.direction);
        canonical.event_ids = normalize_event_ids(&record.event_ids);
        if let Some(existing) = deliveries.iter().find(|d| {
            d.work_id == canonical.work_id
                && d.epoch == canonical.epoch
                && d.member_id == canonical.member_id
        }) {
            return Ok(if same_receipt_content(existing, &canonical) {
                RecordCloseoutDeliveryOutcome::Stored {
                    delivery: existing.clone(),
                    created: false,
                }
            } else {
                RecordCloseoutDeliveryOutcome::ReceiptContentConflict
            });
        }
        let active: Vec<_> = deliveries
            .iter()
            .filter(|d| {
                d.project_id == canonical.project_id
                    && d.task_id == canonical.task_id
                    && d.target_version == canonical.target_version
                    && d.direction_sha256 == canonical.direction_sha256
                    && d.input_fingerprint == canonical.input_fingerprint
                    && DELIVERY_BLOCKING_STATUSES.contains(&d.status.as_str())
            })
            .cloned()
            .collect();
        let q = CloseoutDeliveryBlockerQuery {
            project_id: canonical.project_id.clone(),
            task_id: canonical.task_id.clone(),
            target_version: canonical.target_version,
            direction: Some(canonical.direction.clone()),
            direction_sha256: Some(canonical.direction_sha256.clone()),
            input_fingerprint: canonical.input_fingerprint.clone(),
            attempt_purpose: canonical.attempt_purpose.clone(),
            work_id: Some(canonical.work_id),
        };
        if let Some(reason) = delivery_blocker_reason(
            &active,
            &q,
            Some(&canonical.member_id),
            check.viewer_privileged,
        ) {
            return Ok(RecordCloseoutDeliveryOutcome::DuplicateBlocked { reason });
        }
        canonical.delivery_id = (deliveries.len() as i64) + 1;
        deliveries.push(canonical.clone());
        let mut events = self.events.lock().unwrap();
        let mut ev = submit_event.clone();
        ev.event_id = (events.len() as i64) + 1;
        ev.delivery_id = canonical.delivery_id;
        events.push(ev);
        Ok(RecordCloseoutDeliveryOutcome::Stored {
            delivery: canonical,
            created: true,
        })
    }

    async fn closeout_delivery_by_attempt(
        &self,
        work_id: u64,
        epoch: u64,
        member_id: &str,
    ) -> Result<Option<CloseoutDeliveryRecord>, DataError> {
        Ok(self
            .deliveries
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.work_id == work_id && d.epoch == epoch && d.member_id == member_id)
            .cloned())
    }

    async fn closeout_delivery_by_id(
        &self,
        delivery_id: i64,
    ) -> Result<Option<CloseoutDeliveryRecord>, DataError> {
        Ok(self
            .deliveries
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.delivery_id == delivery_id)
            .cloned())
    }

    async fn list_closeout_deliveries(
        &self,
        project_id: &str,
        task_id: &str,
        member_filter: Option<&str>,
        after_delivery_id: i64,
        limit: i64,
    ) -> Result<CloseoutDeliveryPage, DataError> {
        let mut rows: Vec<_> = self
            .deliveries
            .lock()
            .unwrap()
            .iter()
            .filter(|d| {
                d.project_id == project_id
                    && d.task_id == task_id
                    && d.delivery_id > after_delivery_id
                    && member_filter.is_none_or(|m| d.member_id == m)
            })
            .cloned()
            .collect();
        rows.sort_by_key(|d| d.delivery_id);
        let lim = limit.clamp(1, 200) as usize;
        let has_more = rows.len() > lim;
        rows.truncate(lim);
        let next_after_delivery_id = if has_more {
            rows.last().map(|d| d.delivery_id)
        } else {
            None
        };
        Ok(CloseoutDeliveryPage {
            deliveries: rows,
            has_more,
            next_after_delivery_id,
        })
    }

    async fn list_active_closeout_deliveries(
        &self,
        project_id: &str,
        task_id: &str,
        target_version: u64,
        dir_sha: &str,
        input_fingerprint: &str,
    ) -> Result<Vec<CloseoutDeliveryRecord>, DataError> {
        let mut rows: Vec<_> = self
            .deliveries
            .lock()
            .unwrap()
            .iter()
            .filter(|d| {
                d.project_id == project_id
                    && d.task_id == task_id
                    && d.target_version == target_version
                    && d.direction_sha256 == dir_sha
                    && d.input_fingerprint == input_fingerprint
                    && DELIVERY_BLOCKING_STATUSES.contains(&d.status.as_str())
            })
            .cloned()
            .collect();
        rows.sort_by_key(|d| d.delivery_id);
        Ok(rows)
    }

    async fn transition_closeout_delivery(
        &self,
        delivery_id: i64,
        expected_epoch: u64,
        expected_review_version: Option<u64>,
        expected_status: Option<&str>,
        allowed_from: &[&str],
        new_status: &str,
        event: &CloseoutDeliveryEventRecord,
    ) -> Result<Option<(CloseoutDeliveryRecord, Vec<CloseoutDeliveryEventRecord>)>, DataError> {
        let mut deliveries = self.deliveries.lock().unwrap();
        let Some(item) = deliveries.iter_mut().find(|d| d.delivery_id == delivery_id) else {
            return Ok(None);
        };
        if item.epoch != expected_epoch
            || expected_review_version.is_some_and(|rv| item.review_version != rv)
            || expected_status.is_some_and(|st| item.status != st)
            || !allowed_from.contains(&item.status.as_str())
        {
            return Err(DataError::Conflict("conflict".into()));
        }
        item.status = new_status.into();
        item.review_version += 1;
        item.updated_at = event.created_at;
        let updated = item.clone();
        let mut events = self.events.lock().unwrap();
        let mut ev = event.clone();
        ev.event_id = (events.len() as i64) + 1;
        ev.delivery_id = delivery_id;
        events.push(ev);
        let trail = events
            .iter()
            .filter(|e| e.delivery_id == delivery_id)
            .cloned()
            .collect();
        Ok(Some((updated, trail)))
    }

    async fn list_closeout_delivery_events(
        &self,
        delivery_id: i64,
    ) -> Result<Vec<CloseoutDeliveryEventRecord>, DataError> {
        Ok(self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.delivery_id == delivery_id)
            .cloned()
            .collect())
    }
}

fn closeout_state() -> AppState {
    let catalog = Arc::new(
        ResearchProjectCatalog::from_json_str(
            &json!({
                "schema_version": 1,
                "projects": [{
                    "project_id": "p",
                    "display_name": "Pilot",
                    "status": "active",
                    "version": "v1",
                    "summary": "s",
                    "directions": [{"id": "A", "label": "A", "description": "d"}],
                    "maintainers": [],
                    "cost_hint": "",
                    "acceptance": [],
                    "recent_results": [],
                    "task_bindings": [{
                        "task_id": "t",
                        "authorization_source": "approved",
                        "allowed_work_types": ["exploration"],
                        "max_concurrent": 2
                    }]
                }]
            })
            .to_string(),
        )
        .unwrap(),
    );
    let svc = Arc::new(ResearchCloseoutService::new(
        Arc::new(InMemCloseout::default()),
        catalog,
    ));
    let read: Arc<dyn ReadService> = Arc::new(StubService {
        runtime_result: Ok(runtime_info()),
        live_error: None,
        worker_feed: WorkerFeed::Empty,
        closeout: Some(svc),
    });
    AppState::new(read).with_routes([RouteGroup::ResearchCloseout].into_iter().collect())
}

#[tokio::test]
async fn closeout_routes_enforce_auth_csrf_traffic_methods_and_pagination() {
    let st = closeout_state().with_github_web(Some(Arc::new(MockWebFlow {
        origin: "https://web.example.test",
    })));
    assert!(st.serves_natively(
        &axum::http::Method::GET,
        "/api/research/closeout/deliveries"
    ));
    assert!(st.serves_natively(
        &axum::http::Method::POST,
        "/api/research/closeout/deliveries"
    ));
    assert!(st.serves_natively(
        &axum::http::Method::GET,
        "/api/research/closeout/delivery-blocker"
    ));
    assert!(st.serves_natively(
        &axum::http::Method::POST,
        "/api/research/closeout/delivery-blocker"
    ));
    assert!(st.serves_natively(
        &axum::http::Method::POST,
        "/api/research/closeout/deliveries/decision"
    ));

    let app = build_router(st.clone());

    // 401 anonymous, 403 verifier & prover-instance, 405 DELETE, 415 missing content-type, 413 oversized.
    let (s, _, _) = call(
        app.clone(),
        request("/api/research/closeout/deliveries?project_id=p&task_id=t"),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    for tok in ["verifier", "prover-instance"] {
        let (s, _, _) = call(
            app.clone(),
            request_with_token(
                "/api/research/closeout/deliveries?project_id=p&task_id=t",
                tok,
            ),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{tok}");
    }
    let del = Request::builder()
        .method("DELETE")
        .uri("/api/research/closeout/deliveries")
        .header(header::AUTHORIZATION, "Bearer member")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        call(app.clone(), del).await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );

    let wrong_ct = Request::builder()
        .method("POST")
        .uri("/api/research/closeout/deliveries")
        .header(header::AUTHORIZATION, "Bearer member")
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(
        call(app.clone(), wrong_ct).await.0,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    let big = Request::builder()
        .method("POST")
        .uri("/api/research/closeout/deliveries")
        .header(header::AUTHORIZATION, "Bearer member")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(vec![b' '; 70 * 1024]))
        .unwrap();
    assert_eq!(
        call(app.clone(), big).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // Cookie CSRF: missing or mismatched Origin rejected with 403; matching Origin succeeds.
    let cookie = session_cookie_for("member");
    let body = json!({
        "project_id": "p", "task_id": "t", "target_version": 1, "direction": "A",
        "input_fingerprint": "fp-1", "attempt_purpose": "new", "work_id": 1,
        "instance_id": "Ada:inst", "epoch": 1, "event_ids": []
    });
    for origin in [None, Some("https://evil.example.test")] {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/research/closeout/deliveries")
            .header(header::COOKIE, format!("__Host-proofmesh_session={cookie}"))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(o) = origin {
            req = req.header(header::ORIGIN, o);
        }
        let (s, _, _) = call(app.clone(), req.body(Body::from(body.to_string())).unwrap()).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "origin={origin:?}");
    }
    let ok_cookie = Request::builder()
        .method("POST")
        .uri("/api/research/closeout/deliveries")
        .header(header::COOKIE, format!("__Host-proofmesh_session={cookie}"))
        .header(header::ORIGIN, "https://web.example.test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (s, h, _) = call(app.clone(), ok_cookie).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(header_text(&h, "cache-control"), "no-store");

    // Second record with long direction via pure Bearer (no Origin).
    let long_dir = "方向".repeat(1200);
    let body2 = json!({
        "project_id": "p", "task_id": "t", "target_version": 1, "direction": long_dir,
        "input_fingerprint": "fp-2", "attempt_purpose": "new", "work_id": 2,
        "instance_id": "Ada:inst", "epoch": 1, "event_ids": []
    });
    let (s, _, _) = call(
        app.clone(),
        post_json("/api/research/closeout/deliveries", Some("member"), body2),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // POST /delivery-blocker with long direction.
    let (s, _, bytes) = call(
        app.clone(),
        post_json(
            "/api/research/closeout/delivery-blocker",
            Some("member2"),
            json!({
                "project_id": "p", "task_id": "t", "target_version": 1,
                "direction": long_dir, "input_fingerprint": "fp-2",
                "attempt_purpose": "new"
            }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let p = json(&bytes);
    assert_eq!(p["blocked"], true);
    assert_eq!(p["advisory"], true);
    assert!(!p["reason"].as_str().unwrap().contains("Ada"));

    // GET /deliveries pagination & bad limit.
    let (s, _, _) = call(
        app.clone(),
        request_with_token(
            "/api/research/closeout/deliveries?project_id=p&task_id=t&limit=201",
            "member",
        ),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _, b1) = call(
        app.clone(),
        request_with_token(
            "/api/research/closeout/deliveries?project_id=p&task_id=t&limit=1",
            "member",
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let p1 = json(&b1);
    assert_eq!(p1["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(p1["has_more"], true);
    assert_eq!(p1["next_after_delivery_id"], 1);
    let (s, _, b2) = call(
        app.clone(),
        request_with_token(
            "/api/research/closeout/deliveries?project_id=p&task_id=t&after_delivery_id=1&limit=1",
            "member",
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(json(&b2)["has_more"], false);

    // Other prover cannot decide Ada's delivery -> uniform 404.
    let (s, _, _) = call(
        app.clone(),
        post_json(
            "/api/research/closeout/deliveries/decision",
            Some("member2"),
            json!({"delivery_id": 1, "epoch": 1, "action": "accepted"}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Named planner approves Ada's delivery.
    let (s, _, dec_bytes) = call(
        app.clone(),
        post_json(
            "/api/research/closeout/deliveries/decision",
            Some("named-planner"),
            json!({"delivery_id": 1, "epoch": 1, "action": "accepted", "expected_review_version": 0}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(json(&dec_bytes)["delivery"]["status"], "accepted");

    // TrafficMode::Enforce charges GET /deliveries and returns 429 once daily budget exhausted.
    let limited = build_router(st.with_traffic(TrafficConfig {
        mode: TrafficMode::Enforce,
        daily_bytes: 10,
        ..Default::default()
    }));
    let (s1, _, _) = call(
        limited.clone(),
        request_with_token(
            "/api/research/closeout/deliveries?project_id=p&task_id=t",
            "member",
        ),
    )
    .await;
    let (s2, _, _) = call(
        limited,
        request_with_token(
            "/api/research/closeout/deliveries?project_id=p&task_id=t",
            "member",
        ),
    )
    .await;
    assert!(s1 == StatusCode::TOO_MANY_REQUESTS || s2 == StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn closeout_e1b_routes_enforce_auth_same_origin_and_native_routing() {
    let st = closeout_state().with_github_web(Some(Arc::new(MockWebFlow {
        origin: "https://web.example.test",
    })));
    for path in [
        "/api/research/closeout/reviews/queue",
        "/api/research/closeout/receipts",
        "/api/research/closeout/aux",
        "/api/research/closeout/subscriptions",
        "/api/research/closeout/inbox",
        "/api/research/closeout/reactivations",
        "/api/research/closeout/summary",
    ] {
        assert!(st.serves_natively(&axum::http::Method::GET, path), "{path}");
    }
    for path in [
        "/api/research/closeout/reviews/assign",
        "/api/research/closeout/receipts",
        "/api/research/closeout/aux/claim",
        "/api/research/closeout/subscriptions",
        "/api/research/closeout/inbox/ingest",
        "/api/research/closeout/reactivations",
    ] {
        assert!(
            st.serves_natively(&axum::http::Method::POST, path),
            "{path}"
        );
    }
    let app = build_router(st);
    // Unauthenticated GET -> 401.
    let (s, _, _) = call(
        app.clone(),
        Request::builder()
            .uri("/api/research/closeout/summary")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // Cross-origin cookie POST -> 403.
    let cookie = session_cookie_for("member");
    let (s, _, _) = call(
        app.clone(),
        Request::builder()
            .method(axum::http::Method::POST)
            .uri("/api/research/closeout/subscriptions")
            .header(header::COOKIE, format!("__Host-proofmesh_session={cookie}"))
            .header("origin", "https://evil.example.test")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"project_id":"p"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Unwired extended repository fails closed with 503.
    let (s, _, _) = call(
        app,
        request_with_token("/api/research/closeout/summary", "member"),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
}
