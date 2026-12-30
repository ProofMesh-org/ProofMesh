#[tokio::test]
async fn verification_jobs_and_task_policy_enforce_same_origin_for_cookies_and_allow_bearer() {
    let origin = "https://proofmesh.atan2.cc";
    let app = build_router(
        state_with(&[RouteGroup::Mcp, RouteGroup::Planner])
            .with_github_web(Some(Arc::new(CsrfWebFlow(origin))))
            .with_mcp_service(Some(Arc::new(AcceptingMcp)))
            .with_planner_service(Some(Arc::new(AcceptingPolicyPlanner))),
    );

    let member_cookie = format!(
        "{}={}",
        crate::extract::SESSION_COOKIE,
        session_cookie_for("member")
    );
    let admin_cookie = format!(
        "{}={}",
        crate::extract::SESSION_COOKIE,
        session_cookie_for("admin")
    );

    // 1. POST /api/verification-jobs
    let cross_origin_job = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/verification-jobs")
        .header(header::COOKIE, &member_cookie)
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, body) = call(app.clone(), cross_origin_job).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let missing_origin_job = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/verification-jobs")
        .header(header::COOKIE, &member_cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, body) = call(app.clone(), missing_origin_job).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let same_origin_job = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/verification-jobs")
        .header(header::COOKIE, &member_cookie)
        .header(header::ORIGIN, origin)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, _) = call(app.clone(), same_origin_job).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let bearer_job = post_json("/api/verification-jobs", Some("member"), json!({}));
    let (status, _, _) = call(app.clone(), bearer_job).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // 2. POST /api/tasks/t1/policy
    let cross_origin_policy = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/tasks/t1/policy")
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"priority":20}"#))
        .unwrap();
    let (status, _, body) = call(app.clone(), cross_origin_policy).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let missing_origin_policy = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/tasks/t1/policy")
        .header(header::COOKIE, &admin_cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"priority":20}"#))
        .unwrap();
    let (status, _, body) = call(app.clone(), missing_origin_policy).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "same-origin request required");

    let same_origin_policy = Request::builder()
        .method(axum::http::Method::POST)
        .uri("/api/tasks/t1/policy")
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, origin)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"priority":20}"#))
        .unwrap();
    let (status, _, body) = call(app.clone(), same_origin_policy).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["task_id"], "t1");
    assert_eq!(json(&body)["priority"], 20);

    let bearer_policy = post_json(
        "/api/tasks/t1/policy",
        Some("admin"),
        json!({"priority": 25}),
    );
    let (status, _, body) = call(app, bearer_policy).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body)["task_id"], "t1");
    assert_eq!(json(&body)["priority"], 25);
}

#[tokio::test]
async fn task_policy_validates_and_forwards_expected_co_planners() {
    let app = build_router(
        state_with(&[RouteGroup::Planner])
            .with_planner_service(Some(Arc::new(AcceptingPolicyPlanner))),
    );
    for path in ["/api/tasks/t1/policy", "/api/v4/tasks/t1/policy"] {
        let post = |token, expected| {
            post_json(
                path,
                Some(token),
                json!({"co_planners":["bob"], "expected_co_planners":expected}),
            )
        };
        for bad in [json!(null), json!("lin"), json!(["lin", 1])] {
            assert_eq!(
                call(app.clone(), post("admin", bad)).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        let (status, _, body) = call(app.clone(), post("admin", json!([]))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body)["co_planners"], json!(["bob"]));
        assert_eq!(
            call(app.clone(), post("admin", json!(["lin"]))).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            call(app.clone(), post("named-planner", json!(["lin"])))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
}
