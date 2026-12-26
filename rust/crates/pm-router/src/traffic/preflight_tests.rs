use super::*;
use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use pm_service::auth::AuthContext;
use std::time::Duration;

fn member_context(member: &str, role: &str) -> AuthContext {
    AuthContext {
        member_id: Some(member.into()),
        roles: [role.into()].into_iter().collect(),
        primary_role: Some(role.into()),
        ..Default::default()
    }
}

fn traffic_test_config(mode: TrafficMode) -> TrafficConfig {
    TrafficConfig {
        mode,
        member_bytes_per_sec: 1024 * 1024,
        global_bytes_per_sec: 1024 * 1024,
        requests_per_sec: 1,
        burst_seconds: 1,
        daily_bytes: 0,
    }
}

#[test]
fn preflight_rejects_byte_debt_without_charging_twice() {
    let traffic = Arc::new(Traffic::new(TrafficConfig {
        mode: TrafficMode::Enforce,
        member_bytes_per_sec: 10,
        global_bytes_per_sec: 100,
        requests_per_sec: 100,
        burst_seconds: 1,
        daily_bytes: 0,
    }));
    let auth = member_context("Ada", "prover");
    let response = traffic.apply(
        &Method::GET,
        &auth,
        Query::TASKS,
        Response::new(Body::from(vec![0; 20])),
    );
    assert_eq!(response.status(), StatusCode::OK);
    let denied = traffic
        .preflight(&Method::GET, &auth, Query::TASKS)
        .expect("byte debt should reject before the backend");
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(denied.headers().contains_key(header::RETRY_AFTER));
    let other = member_context("Bob", "prover");
    assert!(traffic
        .preflight(&Method::GET, &other, Query::TASKS)
        .is_none());
    assert_eq!(
        traffic
            .apply(
                &Method::GET,
                &other,
                Query::TASKS,
                Response::new(Body::from("ok")),
            )
            .status(),
        StatusCode::OK
    );
    let mut metrics = String::new();
    traffic.append_metrics(&mut metrics);
    assert!(metrics.contains(
        "proofmesh_query_requests_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 2"
    ));
    assert!(metrics.contains(
        "proofmesh_query_over_limit_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 1"
    ));
    assert!(metrics.contains(
        "proofmesh_query_rejected_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 1"
    ));
}

#[test]
fn admitted_preflight_does_not_charge_or_create_metrics_state() {
    let traffic = Arc::new(Traffic::new(traffic_test_config(TrafficMode::Enforce)));
    let ada = member_context("Ada", "prover");
    assert!(traffic
        .preflight(&Method::GET, &ada, Query::TASKS)
        .is_none());
    let mut metrics = String::new();
    traffic.append_metrics(&mut metrics);
    assert!(metrics.is_empty());

    assert_eq!(
        traffic
            .apply(
                &Method::GET,
                &ada,
                Query::TASKS,
                Response::new(Body::from("ok")),
            )
            .status(),
        StatusCode::OK
    );
    let bob = member_context("Bob", "prover");
    assert!(traffic
        .preflight(&Method::GET, &bob, Query::TASKS)
        .is_none());
    metrics.clear();
    traffic.append_metrics(&mut metrics);
    assert!(metrics.contains("member=\"Ada\",route=\"tasks\"} 1"));
    assert!(!metrics.contains("member=\"Bob\""));
}

#[test]
fn preflight_allows_a_member_after_request_refill() {
    let traffic = Arc::new(Traffic::new(traffic_test_config(TrafficMode::Enforce)));
    let auth = member_context("Ada", "prover");
    assert_eq!(
        traffic
            .apply(
                &Method::GET,
                &auth,
                Query::TASKS,
                Response::new(Body::from("ok")),
            )
            .status(),
        StatusCode::OK
    );
    {
        let mut ledger = traffic.ledger.lock().unwrap();
        let member = ledger
            .members
            .get_mut(&Principal::Member("Ada".into()))
            .unwrap();
        member.requests.tokens = -1.0;
        member.requests.updated = Instant::now() - Duration::from_secs(2);
    }
    assert!(traffic
        .preflight(&Method::GET, &auth, Query::TASKS)
        .is_none());
}

#[test]
fn preflight_rejects_a_full_daily_cap_until_utc_midnight() {
    let traffic = Arc::new(Traffic::new(TrafficConfig {
        daily_bytes: 1,
        ..traffic_test_config(TrafficMode::Enforce)
    }));
    let auth = member_context("Ada", "prover");
    assert_eq!(
        traffic
            .apply(
                &Method::GET,
                &auth,
                Query::TASKS,
                Response::new(Body::from("x")),
            )
            .status(),
        StatusCode::OK
    );
    let denied = traffic
        .preflight(&Method::GET, &auth, Query::TASKS)
        .expect("daily cap should reject before the backend");
    assert_eq!(denied.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(denied
        .headers()
        .get(header::RETRY_AFTER)
        .is_some_and(|value| value.to_str().unwrap().parse::<u64>().unwrap() > 0));
}

#[test]
fn preflight_rejects_global_byte_debt_for_every_member() {
    let traffic = Arc::new(Traffic::new(TrafficConfig {
        member_bytes_per_sec: 100,
        global_bytes_per_sec: 10,
        ..traffic_test_config(TrafficMode::Enforce)
    }));
    let first = member_context("Ada", "prover");
    assert_eq!(
        traffic
            .apply(
                &Method::GET,
                &first,
                Query::TASKS,
                Response::new(Body::from(vec![0; 20])),
            )
            .status(),
        StatusCode::OK
    );
    let other = member_context("Bob", "prover");
    assert_eq!(
        traffic
            .preflight(&Method::GET, &other, Query::TASKS)
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[test]
fn preflight_rejects_request_debt_before_a_conditional_304() {
    let traffic = Arc::new(Traffic::new(traffic_test_config(TrafficMode::Enforce)));
    let auth = member_context("Ada", "prover");
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    assert_eq!(
        traffic
            .apply(&Method::GET, &auth, Query::LIVE, response)
            .status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        traffic
            .preflight(&Method::GET, &auth, Query::LIVE)
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[test]
fn observe_mode_records_over_limit_without_rejection() {
    let traffic = Arc::new(Traffic::new(traffic_test_config(TrafficMode::Observe)));
    let auth = member_context("Ada", "prover");
    for _ in 0..2 {
        assert_eq!(
            traffic
                .apply(
                    &Method::GET,
                    &auth,
                    Query::TASKS,
                    Response::new(Body::from("ok")),
                )
                .status(),
            StatusCode::OK
        );
    }
    let mut metrics = String::new();
    traffic.append_metrics(&mut metrics);
    assert!(metrics.contains(
        "proofmesh_query_requests_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 2"
    ));
    assert!(metrics.contains(
        "proofmesh_query_over_limit_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 1"
    ));
    assert!(metrics.contains(
        "proofmesh_query_rejected_total{kind=\"member\",member=\"Ada\",route=\"tasks\"} 0"
    ));
}
