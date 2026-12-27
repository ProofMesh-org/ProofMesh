use super::*;

#[tokio::test]
async fn node_attribution_admin_gate_and_post_contract() {
    let get = "/api/admin/nodes/n";
    let post = "/api/admin/nodes/n/contributor";
    let payload = json!({"contributor":"Alice:cli","reason":"on behalf of Alice"});
    let disabled = build_router(full_wired_state(&RouteGroup::CORE_READ));
    let app = build_router(full_wired_state(&[RouteGroup::AdminControl]));
    let endpoints = crate::routes::endpoint_directory();
    assert_eq!(endpoints["admin_node"], "/api/admin/nodes/{node_id}");
    assert_eq!(
        endpoints["admin_node_contributor"],
        "/api/admin/nodes/{node_id}/contributor"
    );
    for request in [
        request_with_token(get, "admin"),
        post_json(post, Some("admin"), payload.clone()),
    ] {
        assert_eq!(
            call(disabled.clone(), request).await.0,
            StatusCode::NOT_FOUND
        );
    }
    for (token, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some("member"), StatusCode::FORBIDDEN),
        (Some("named-planner"), StatusCode::FORBIDDEN),
        (Some("prover-instance"), StatusCode::FORBIDDEN),
        (Some("verifier"), StatusCode::FORBIDDEN),
        // Named admin and Host credentials reach the unwired account service.
        (Some("admin"), StatusCode::SERVICE_UNAVAILABLE),
        (Some("planner"), StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let query = token.map_or_else(|| request(get), |t| request_with_token(get, t));
        for req in [query, post_json(post, token, payload.clone())] {
            assert_eq!(call(app.clone(), req).await.0, expected, "{token:?}");
        }
    }
    let mut cross_origin = post_json(post, Some("admin"), payload);
    cross_origin
        .headers_mut()
        .insert(header::ORIGIN, "https://other.example".parse().unwrap());
    assert_eq!(
        call(app.clone(), cross_origin).await.0,
        StatusCode::FORBIDDEN
    );
    for invalid in [
        json!({"reason":"missing contributor"}),
        json!({"contributor":"Alice"}),
        json!({"contributor":"Alice","reason":"r","actor":"spoof"}),
        json!({"contributor":"Alice","reason":"r","expected_contributor":1}),
    ] {
        let req = post_json(post, Some("admin"), invalid);
        assert_eq!(call(app.clone(), req).await.0, StatusCode::BAD_REQUEST);
    }
    for req in [
        request_with_token(post, "admin"),
        post_json(get, Some("admin"), json!({})),
    ] {
        assert_eq!(call(app.clone(), req).await.0, StatusCode::NOT_FOUND);
    }
}
