use super::*;
use std::time::Duration;

#[test]
fn metrics_group_samples_under_one_counter_type_per_family() {
    let traffic = Arc::new(Traffic::new(TrafficConfig::default()));
    let auth = AuthContext {
        member_id: Some("a\"b\\c\nd".into()),
        ..Default::default()
    };
    for query in [Query::TASKS, Query::QUEUE] {
        traffic.apply(&Method::GET, &auth, query, Response::new(Body::from("abc")));
    }
    let mut output = String::new();
    traffic.append_metrics(&mut output);
    let mut lines = output.lines().filter(|line| !line.starts_with("# HELP "));
    for (metric, value) in [
        ("requests", 1),
        ("body_bytes", 3),
        ("over_limit", 0),
        ("rejected", 0),
    ] {
        let name = format!("proofmesh_query_{metric}_total");
        assert_eq!(lines.next().unwrap(), format!("# TYPE {name} counter"));
        for route in ["dispatch_queue", "tasks"] {
            assert_eq!(
                lines.next().unwrap(),
                format!(r#"{name}{{kind="member",member="a\"b\\c\nd",route="{route}"}} {value}"#)
            );
        }
    }
    assert_eq!(lines.next(), None);
}

#[test]
fn empty_responses_spend_request_units_even_while_repaying_byte_debt() {
    let config = TrafficConfig {
        mode: TrafficMode::Enforce,
        member_bytes_per_sec: 10,
        global_bytes_per_sec: 10,
        requests_per_sec: 4,
        burst_seconds: 1,
        daily_bytes: 10,
    };
    let traffic = Traffic::new(config);
    let mut ledger = traffic.ledger.lock().unwrap();
    let now = Instant::now();
    let (id, _, admitted) = ledger.charge(config, Principal::Public, Query::TASKS, None, now, 1);
    assert!(admitted);
    ledger.record_frame(&id, Query::TASKS, 20, admitted, now, 1);
    let mut allowed = |bytes| {
        let (_, _, admitted) = ledger.charge(config, id.clone(), Query::TASKS, Some(bytes), now, 1);
        admitted
    };
    assert!(!allowed(1));
    assert!(allowed(0));
    assert!(!allowed(0));
    assert_eq!(ledger.used, 20);
}

#[test]
fn failed_global_check_does_not_spend_member_credit_and_daily_resets() {
    let config = TrafficConfig {
        mode: TrafficMode::Enforce,
        member_bytes_per_sec: 10,
        global_bytes_per_sec: 12,
        requests_per_sec: 8,
        burst_seconds: 1,
        daily_bytes: 22,
    };
    let traffic = Traffic::new(config);
    let mut ledger = traffic.ledger.lock().unwrap();
    let start = Instant::now();
    let mut send = |id, bytes, seconds| {
        let (_, wait, _) = ledger.charge(
            config,
            id,
            Query::TASK,
            Some(bytes),
            start + Duration::from_secs(seconds),
            86390 + seconds,
        );
        wait
    };
    assert_eq!(send(Principal::Public, 10, 0), 0);
    assert_eq!(send(Principal::Host, 10, 0), 1);
    assert_eq!(send(Principal::Host, 2, 0), 0);
    assert_eq!(send(Principal::Public, 10, 1), 0);
    assert_eq!(send(Principal::Host, 1, 2), 8);
    assert_eq!(send(Principal::Host, 1, 10), 0);
}

#[test]
fn delayed_frame_spends_credit_on_arrival_after_midnight() {
    let config = TrafficConfig {
        mode: TrafficMode::Enforce,
        member_bytes_per_sec: 10,
        global_bytes_per_sec: 10,
        requests_per_sec: 100,
        burst_seconds: 1,
        daily_bytes: 10,
    };
    let traffic = Traffic::new(config);
    let mut ledger = traffic.ledger.lock().unwrap();
    let start = Instant::now();
    let (id, _, admitted) =
        ledger.charge(config, Principal::Public, Query::TASK, None, start, 86399);
    assert!(admitted);
    let midnight = start + Duration::from_secs(1);
    ledger.record_frame(&id, Query::TASK, 10, admitted, midnight, 86400);
    assert_eq!(ledger.day, 1);
    assert_eq!(ledger.used, 10);
    let (_, wait, allowed) =
        ledger.charge(config, id.clone(), Query::TASK, Some(1), midnight, 86400);
    assert!(!allowed);
    assert_eq!(wait, 86400);
    assert_eq!(ledger.members[&id].bytes.tokens, 0.0);
    assert_eq!(ledger.global.tokens, 0.0);
}

#[test]
fn large_response_debt_is_repaid_and_refill_is_capped() {
    let mut bucket = Bucket::new(Instant::now(), 10, 2);
    let start = Instant::now();
    assert_eq!(bucket.wait(start, 50), 0.0);
    bucket.tokens -= 50.0;
    assert_eq!(bucket.wait(start + Duration::from_secs(1), 10), 3.0);
    assert_eq!(bucket.wait(start + Duration::from_secs(100), 50), 0.0);
    assert_eq!(bucket.tokens, 20.0);
}

#[tokio::test]
async fn streamed_fallback_counts_frames_and_preserves_the_body() {
    let traffic = Arc::new(Traffic::new(TrafficConfig {
        mode: TrafficMode::Enforce,
        daily_bytes: 7,
        ..Default::default()
    }));
    let query = Query::mcp("tools/call", Some("inspect_task"), Some("summary")).unwrap();
    assert_eq!(
        Query::mcp("tools/call", Some("inspect_task"), Some("overview"))
            .unwrap()
            .name,
        "mcp_get_task_overview"
    );
    assert_eq!(
        Query::mcp("tools/call", Some("list_work"), Some("dispatch_queue"))
            .unwrap()
            .name,
        "mcp_get_dispatch_queue"
    );
    assert!(Query::mcp("tools/call", Some("list_work"), Some("open_nodes")).is_none());
    assert!(Query::mcp("tools/call", Some("list_tasks"), None).is_none());
    let stream = || Response::new(Body::from_stream(Body::from("payload").into_data_stream()));
    let response = traffic.apply(&Method::POST, &AuthContext::default(), query, stream());
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "payload"
    );
    let next = traffic.apply(&Method::POST, &AuthContext::default(), query, stream());
    assert_eq!(next.status(), StatusCode::TOO_MANY_REQUESTS);
    let mut unchanged = Response::new(Body::from_stream(Body::empty().into_data_stream()));
    *unchanged.status_mut() = StatusCode::NOT_MODIFIED;
    let response = traffic.apply(
        &Method::GET,
        &AuthContext::default(),
        Query::TASKS,
        unchanged,
    );
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    let mut metrics = String::new();
    traffic.append_metrics(&mut metrics);
    assert!(metrics
        .lines()
        .any(|line| line.starts_with("proofmesh_query_body_bytes_total") && line.ends_with(" 7")));
}

#[test]
fn concurrent_reads_cannot_overspend_a_shared_budget() {
    let traffic = Arc::new(Traffic::new(TrafficConfig {
        mode: TrafficMode::Enforce,
        daily_bytes: 8,
        ..Default::default()
    }));
    let workers: Vec<_> = (0..16)
        .map(|_| {
            let traffic = Arc::clone(&traffic);
            std::thread::spawn(move || {
                let response = traffic.apply(
                    &Method::GET,
                    &AuthContext::default(),
                    Query::TASKS,
                    Response::new(Body::from("ab")),
                );
                response.status()
            })
        })
        .collect();
    let passed = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .filter(|status| *status == StatusCode::OK)
        .count();
    assert_eq!(passed, 4);
}
