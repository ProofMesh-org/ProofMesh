mod planner_permission_wiring_tests;

use super::*;

#[tokio::test]
async fn stopped_prover_keeps_committed_result_if_broadcasts_fail_or_stall() {
    let pulse = ProverPulseResult {
        agent_id: "test-agent".into(),
        stop: true,
        enabled: true,
        node_id: None,
        broadcasts: None,
    };
    let error = DomainError::ServiceUnavailable("broadcast query timed out".into());
    assert_eq!(
        attach_prover_broadcasts(pulse.clone(), std::future::ready(Err(error.clone())))
            .await
            .unwrap(),
        pulse,
    );
    assert_eq!(
        attach_prover_broadcasts(pulse.clone(), std::future::pending())
            .await
            .unwrap(),
        pulse,
    );
    let feed = serde_json::json!({"notices": [], "schedule": {"generation": 1}});
    let stopped_pulse =
        attach_prover_broadcasts(pulse.clone(), std::future::ready(Ok(feed.clone())))
            .await
            .unwrap();
    assert_eq!(stopped_pulse.broadcasts, Some(feed.clone()));

    let running_pulse = ProverPulseResult {
        stop: false,
        ..pulse
    };
    assert_eq!(
        attach_prover_broadcasts(
            running_pulse.clone(),
            std::future::ready(Err(error.clone()))
        )
        .await
        .unwrap_err(),
        error,
    );
    let running_pulse = attach_prover_broadcasts(running_pulse, async {
        tokio::time::sleep(STOP_BROADCAST_BUDGET * 2).await;
        Ok(feed.clone())
    })
    .await
    .unwrap();
    assert_eq!(running_pulse.broadcasts, Some(feed));
}

#[tokio::test]
async fn host_metrics_service_renders_points_outbox_anomalies_and_repeated_4xx_families() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct StubPointsRepo(
        std::sync::Mutex<std::collections::VecDeque<pm_data::PendingPointsClaim>>,
    );

    #[async_trait]
    impl pm_data::RuntimeSettingsRepository for StubPointsRepo {
        async fn read_runtime_setting(
            &self,
            _name: &str,
        ) -> Result<Option<pm_domain::RuntimeSettingRecord>, pm_data::DataError> {
            Ok(None)
        }
        async fn read_runtime_settings(
            &self,
            _names: &[&str],
        ) -> Result<BTreeMap<String, pm_domain::RuntimeSettingRecord>, pm_data::DataError> {
            Ok(BTreeMap::new())
        }
        async fn save_runtime_setting_cas(
            &self,
            name: &str,
            expected_version: i64,
            value_json: &str,
        ) -> Result<pm_domain::RuntimeSettingRecord, pm_data::DataError> {
            Ok(pm_domain::RuntimeSettingRecord {
                name: name.into(),
                value_json: value_json.into(),
                version: expected_version + 1,
            })
        }
    }

    #[async_trait]
    impl pm_data::PointsRepository for StubPointsRepo {
        async fn points_runtime_setting(
            &self,
        ) -> Result<Option<pm_domain::RuntimeSettingRecord>, pm_data::DataError> {
            Ok(None)
        }
        async fn point_quote_targets(
            &self,
            _keys: &[(String, String)],
            _now: f64,
        ) -> Result<Vec<Value>, pm_data::DataError> {
            Ok(Vec::new())
        }
        async fn point_confirmed_lease_quote_target(
            &self,
            _task_id: &str,
            _node_id: &str,
            _lease_epoch: i32,
            _member_id: &str,
            _now: f64,
        ) -> Result<Option<pm_data::PointConfirmedLeaseQuoteTarget>, pm_data::DataError> {
            Ok(None)
        }
        async fn points_proof_reward(
            &self,
            _node: &str,
            _version: i32,
            _member: &str,
        ) -> Result<Option<Value>, pm_data::DataError> {
            Ok(None)
        }
        async fn next_points_claim(
            &self,
        ) -> Result<Option<pm_data::PendingPointsClaim>, pm_data::DataError> {
            Ok(self.0.lock().unwrap().pop_front())
        }
        async fn park_rejected_points_claim(
            &self,
            _event_id: i64,
            _attempts: i32,
        ) -> Result<(), pm_data::DataError> {
            Ok(())
        }
        async fn complete_points_claim(
            &self,
            _event_id: i64,
            _decision: &Value,
        ) -> Result<(), pm_data::DataError> {
            Ok(())
        }
        async fn defer_points_claim(
            &self,
            _event_id: i64,
            _attempts: i32,
            _retry_after_secs: u64,
        ) -> Result<(), pm_data::DataError> {
            Ok(())
        }
        async fn points_settlement_cursor(
            &self,
            _window_start: &str,
            _roster_sha256: &str,
        ) -> Result<usize, pm_data::DataError> {
            Ok(0)
        }
        async fn advance_points_settlement_cursor(
            &self,
            _window_start: &str,
            _roster_sha256: &str,
            _next_worker: usize,
        ) -> Result<(), pm_data::DataError> {
            Ok(())
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for (status, body) in [
            ("409 Conflict", b"{\"detail\":\"conflict\"}" as &[u8]),
            ("401 Unauthorized", b"{\"detail\":\"bad token\"}" as &[u8]),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                req.push(stream.read_u8().await.unwrap());
            }
            let headers = String::from_utf8_lossy(&req);
            let len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut payload = vec![0u8; len];
            if len > 0 {
                stream.read_exact(&mut payload).await.unwrap();
            }
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
        }
    });

    let repo = Arc::new(StubPointsRepo(std::sync::Mutex::new(
        std::collections::VecDeque::from([
            pm_data::PendingPointsClaim {
                event_id: 1,
                attempts: 5,
                payload: serde_json::json!({
                    "idempotency_key": "k-host-409",
                    "user_id": "ada",
                    "claim_type": "PROOF_SOLVED",
                }),
            },
            pm_data::PendingPointsClaim {
                event_id: 2,
                attempts: 1,
                payload: serde_json::json!({
                    "idempotency_key": "k-host-401",
                    "user_id": "ada",
                    "claim_type": "PROOF_SOLVED",
                }),
            },
        ]),
    )));
    let client =
        pm_service::points::PointsServiceClient::new(&format!("http://{addr}"), "secret".into())
            .unwrap();
    let runtime = pm_service::points::PointsRuntime::new(
        repo,
        pm_service::points::ScoringMode::Microservice,
        Some(client),
    );
    let telemetry = Arc::new(
        HostTelemetry::new(Arc::new(RouterTelemetry::new()), None)
            .with_points_outbox(runtime.outbox_metrics().clone()),
    );
    runtime.flush_claims().await.unwrap();
    server.await.unwrap();

    let metrics_service = HostMetricsService::new(MetricsExportService::new(), telemetry);
    let body = metrics_service.render_metrics(100.0).await.unwrap();

    assert!(body.contains("# HELP proofmesh_rust_points_outbox_anomalies_total "));
    assert!(body.contains("# TYPE proofmesh_rust_points_outbox_anomalies_total counter\n"));
    for (kind, expected) in [
        ("conflict_409", 1),
        ("rejected_4xx", 0),
        ("auth_failed", 1),
        ("malformed_2xx", 0),
        ("invalid_2xx", 0),
        ("legacy_pool_budget", 0),
        ("defer_error", 0),
    ] {
        assert!(
            body.contains(&format!(
                "proofmesh_rust_points_outbox_anomalies_total{{kind=\"{kind}\"}} {expected}\n"
            )),
            "unexpected outbox anomaly count for {kind} in /metrics output:\n{body}"
        );
    }
    assert!(
        !body.contains("proofmesh_rust_points_outbox_anomalies_total{kind=\"repeated_4xx\"}"),
        "repeated_4xx must not be mixed into proofmesh_rust_points_outbox_anomalies_total:\n{body}"
    );
    assert!(body.contains("# HELP proofmesh_rust_points_outbox_repeated_4xx_total "));
    assert!(body.contains("# TYPE proofmesh_rust_points_outbox_repeated_4xx_total counter\n"));
    assert!(body.contains("proofmesh_rust_points_outbox_repeated_4xx_total 1\n"));
}
