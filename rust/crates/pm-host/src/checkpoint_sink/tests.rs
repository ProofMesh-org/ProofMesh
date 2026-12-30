use super::*;
use pm_domain::checkpoint::{
    CheckpointEvent, CheckpointOutcome, CHECKPOINT_ENABLED_ENV, CHECKPOINT_PATH_ENV,
    CHECKPOINT_SLOW_MS_ENV,
};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

#[test]
fn blank_archive_fields_are_absent() {
    let cfg = CheckpointSinkConfig::from_lookup(|key| match key {
        "PROOFMESH_ARCHIVE_DIR" | "PROOFMESH_ARCHIVE_BUDGET_BYTES" => Some(" \t ".into()),
        _ => None,
    });
    assert!(cfg.archive_dir.is_none());
    assert!(cfg.archive_budget.is_none());
    assert!(CheckpointLayer::from_config(&cfg).is_ok());
}

#[test]
fn disabled_creates_nothing_and_enabled_persists_only_redacted_failure() {
    use serde_json::json;
    let root = std::env::temp_dir().join(format!(
        "pm-checkpoint-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = root.join("events.jsonl");
    for enabled in [false, true] {
        let cfg = CheckpointSinkConfig::from_lookup(|key| match key {
            CHECKPOINT_ENABLED_ENV if enabled => Some("1".into()),
            CHECKPOINT_PATH_ENV => Some(path.to_str().unwrap().into()),
            CHECKPOINT_SLOW_MS_ENV => Some("50".into()),
            _ => None,
        });
        assert_eq!(cfg.enabled, enabled);
        assert_eq!(cfg.slow_ms, 50.);
        assert_eq!(cfg.path.as_ref(), Some(&path));
        let sink = CheckpointLayer::from_config(&cfg).unwrap();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(sink), || {
            let ev = CheckpointEvent::new("worker", "verifier_queue", "worker.slot.complete")
                .outcome(CheckpointOutcome::Error)
                .elapsed_ms(123.456)
                .job_id(Some("vj_1234"))
                .worker_id(Some("w-1"))
                .error_code(Some(
                    "Bearer fixture-only dsn=postgresql://u:synthetic@db/pm",
                ))
                .anomaly("complete_409_conflict")
                .anomaly("complete_409_conflict")
                .detail_kv("token", json!("raw-canary"))
                .detail_kv("kproof", json!("binary-canary"))
                .detail_kv("note", json!("session pm_web_fixture123 \u{202e} rtl"))
                .detail_kv("http_status", json!(409));
            tracing::info!(target:CHECKPOINT_TARGET,checkpoint_json=%ev.to_json_line());
        });
        if !enabled {
            assert!(!root.exists());
        }
    }
    let line = std::fs::read_to_string(&path).unwrap();
    assert_eq!(line.lines().count(), 1);
    let record: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(record["schema"], pm_domain::checkpoint::CHECKPOINT_SCHEMA);
    assert_eq!(record["outcome"], "error");
    assert_eq!(record["elapsed_ms"], 123.46);
    assert_eq!(record["slow"], true);
    assert_eq!(
        record["anomaly_flags"],
        json!(["complete_409_conflict", "slow_stage"])
    );
    for key in ["token", "kproof"] {
        assert_eq!(record["detail"][key], "<REDACTED>");
    }
    assert_eq!(record["detail"]["http_status"], 409);
    for private in [
        "raw-canary",
        "binary-canary",
        "fixture-only",
        "synthetic",
        "fixture123",
        "\u{202e}",
    ] {
        assert!(!line.contains(private));
    }
    assert!(record["error_code"]
        .as_str()
        .unwrap()
        .contains("postgresql://u:<REDACTED>@db/pm"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn captures_span_request_id_and_tags_slow_stage() {
    let dir = std::env::temp_dir().join(format!(
        "pm-cp-sink-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = dir.join("checkpoints.jsonl");
    let cfg = CheckpointSinkConfig {
        enabled: true,
        archive_dir: None,
        archive_budget: None,
        path: Some(path.clone()),
        slow_ms: 50.0,
    };
    let layer = CheckpointLayer::from_config(&cfg).expect("layer");
    let subscriber = tracing_subscriber::registry().with(layer);

    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("pm_req", request_id = "pm-test-req-42");
        let _enter = span.enter();
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.claim.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(75.5)
            .node_id(Some("n_root"));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    });

    let text = std::fs::read_to_string(&path).expect("read jsonl");
    let parsed: Value = serde_json::from_str(text.trim()).expect("parse jsonl");
    assert_eq!(parsed["request_id"], "pm-test-req-42");
    assert_eq!(parsed["slow"], true);
    assert!(parsed["anomaly_flags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "slow_stage"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn optional_archive_accepts_enriched_checkpoints_without_legacy_file() {
    use pm_domain::event_stream::{Reader, Record};
    use serde_json::json;
    use std::os::unix::fs::DirBuilderExt;

    let legacy = json!({
        "schema": pm_domain::checkpoint::CHECKPOINT_SCHEMA, "service": "pm-host",
        "ts_ms": 11, "outcome": "error", "elapsed_ms": 9000
    });
    let events = [
        CheckpointEvent::new("host", "synthetic", "sample"),
        CheckpointEvent::new("router", "http", "http.request.done")
            .elapsed_ms(4.6)
            .detail_kv("path", json!("/synthetic-path")),
        CheckpointEvent::new("router", "http", "http.request.done")
            .outcome(CheckpointOutcome::Conflict)
            .elapsed_ms(3.0)
            .detail_kv("status", json!(409)),
        CheckpointEvent::new("router", "http", "http.request.done")
            .outcome(CheckpointOutcome::Timeout)
            .elapsed_ms(5000.0),
        CheckpointEvent::new("router", "http", "http.request.done")
            .outcome(CheckpointOutcome::Error)
            .elapsed_ms(12.0)
            .detail_kv("status", json!(502)),
        CheckpointEvent::new("data", "prover_mcp", "mcp.commit_proof.done").elapsed_ms(1.0),
    ];
    let directory = std::env::temp_dir().join(format!(
        "pm-archive-layer-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let config = CheckpointSinkConfig::from_lookup(|name| {
        (name == "PROOFMESH_ARCHIVE_DIR").then(|| directory.to_string_lossy().into_owned())
    });
    let layer = CheckpointLayer::from_config(&config).unwrap();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let maintenance = layer.start_maintenance(rx).unwrap();
    let subscriber = tracing_subscriber::registry().with(layer);
    let dispatch = tracing::Dispatch::new(subscriber);
    tracing::dispatcher::with_default(&dispatch, || {
        let span = tracing::info_span!("pm_req", request_id = "synthetic-request");
        let _entered = span.enter();
        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %legacy);
        for event in &events {
            tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %event.to_json_line());
        }
    });
    stop.send(true).unwrap();
    maintenance.await.unwrap();
    // Keep the subscriber alive, as in the process-wide tracing registry.
    // The writer can cross an hourly rotation boundary between events.
    let mut segments: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext == "open" || ext == "jsonl")
        })
        .collect();
    segments.sort();
    assert!(segments
        .iter()
        .any(|p| p.extension().is_some_and(|ext| ext == "open")));
    let raw: String = segments
        .into_iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    let mut reader = Reader::default();
    let records: Vec<_> = raw
        .lines()
        .map(|line| {
            let record = reader.read(line.as_bytes(), None).unwrap();
            let row: Value = serde_json::from_str(line).unwrap();
            assert_eq!(record.fields(), &row);
            assert_eq!(row["schema"], "pm.event.v2");
            assert!(row["stored_ms"].is_u64());
            assert_eq!(row["request_id"].as_str().unwrap().len(), 64);
            assert_eq!(row["stream"], "diagnostic");
            record
        })
        .collect();
    assert_eq!(records.len(), events.len() + 1);
    let old = records[0].fields();
    assert_eq!(old["stage"], "legacy.checkpoint");
    assert_eq!(
        old["detail"],
        json!({"outcome": "error", "duration_ms": 9000})
    );
    for (record, event) in records[1..].iter().zip(&events) {
        let row = record.fields();
        let stage = match event.stage.as_str() {
            "sample" => "legacy.checkpoint",
            stage => stage,
        };
        assert_eq!(row["stage"], stage);
        assert_eq!(
            row["detail"],
            json!({"outcome": event.outcome, "duration_ms": event.elapsed_ms.round() as u64})
        );
    }

    // Raw sample count, failure fraction and mean latency before dashboard thresholds.
    let http_stats = |records: &[Record]| {
        let mut count = 0;
        let mut errors = 0;
        let mut total_ms = 0;
        for row in records.iter().map(Record::fields) {
            if row["stage"] != "http.request.done" {
                continue;
            }
            match row["detail"]["outcome"].as_str() {
                Some("error" | "timeout") => errors += 1,
                Some("ok" | "conflict") => (),
                _ => continue,
            }
            count += 1;
            total_ms += row["detail"]["duration_ms"].as_u64().unwrap();
        }
        let mean = |n: u64| {
            if count > 0 {
                Some(n as f64 / count as f64)
            } else {
                None
            }
        };
        (count, mean(errors), mean(total_ms))
    };
    assert_eq!(http_stats(&records), (4, Some(0.5), Some(1255.0)));
    assert_eq!(http_stats(&records[..2]), (0, None, None));
    assert!(!raw.contains("synthetic-request"));
    assert!(!raw.contains("synthetic-path"));
    std::fs::remove_dir_all(directory).unwrap();
}

struct CaptureTargetsLayer {
    targets: Arc<Mutex<Vec<String>>>,
}

impl<S: Subscriber> Layer<S> for CaptureTargetsLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if let Ok(mut guard) = self.targets.lock() {
            guard.push(event.metadata().target().to_string());
        }
    }
}

#[test]
fn sibling_layer_receives_normal_logs_when_checkpoint_disabled_and_enabled() {
    use tracing_subscriber::EnvFilter;

    let make_env_filter = || {
        let mut f = EnvFilter::new("info");
        f = f.add_directive(format!("{CHECKPOINT_TARGET}=off").parse().unwrap());
        f
    };

    // 1) Disabled mode: normal INFO logs must still pass through sibling layer,
    //    while checkpoint events are dropped by both layers.
    let disabled_targets = Arc::new(Mutex::new(Vec::new()));
    let disabled_cfg = CheckpointSinkConfig {
        enabled: false,
        archive_dir: None,
        archive_budget: None,
        path: None,
        slow_ms: 250.0,
    };
    let disabled_cp = CheckpointLayer::from_config(&disabled_cfg).expect("layer");
    let disabled_sub = tracing_subscriber::registry()
        .with(
            CaptureTargetsLayer {
                targets: disabled_targets.clone(),
            }
            .with_filter(make_env_filter()),
        )
        .with(disabled_cp.with_filter(CheckpointLayer::layer_filter(disabled_cfg.enabled)));

    tracing::subscriber::with_default(disabled_sub, || {
        tracing::info!(target: "pm_host", "pm-host listening");
        let ev = CheckpointEvent::new("host", "prover_mcp", "disabled.test")
            .outcome(CheckpointOutcome::Ok);
        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
    });

    let captured = disabled_targets.lock().unwrap().clone();
    assert_eq!(captured, vec!["pm_host".to_string()]);

    // 2) Enabled mode: sibling layer STILL receives normal INFO logs (and NOT
    //    pm_checkpoint), while CheckpointLayer captures enriched checkpoint JSONL.
    let dir = std::env::temp_dir().join(format!(
        "pm-cp-sibling-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = dir.join("checkpoints.jsonl");
    let enabled_targets = Arc::new(Mutex::new(Vec::new()));
    let enabled_cfg = CheckpointSinkConfig {
        enabled: true,
        archive_dir: None,
        archive_budget: None,
        path: Some(path.clone()),
        slow_ms: 250.0,
    };
    let enabled_cp = CheckpointLayer::from_config(&enabled_cfg).expect("layer");
    let enabled_sub = tracing_subscriber::registry()
        .with(
            CaptureTargetsLayer {
                targets: enabled_targets.clone(),
            }
            .with_filter(make_env_filter()),
        )
        .with(enabled_cp.with_filter(CheckpointLayer::layer_filter(enabled_cfg.enabled)));

    tracing::subscriber::with_default(enabled_sub, || {
        let span = tracing::info_span!("pm_req", request_id = "pm-sibling-req-7");
        let _enter = span.enter();
        tracing::info!(target: "pm_host", "pm-host listening");
        let ev = CheckpointEvent::new("host", "prover_mcp", "enabled.test")
            .outcome(CheckpointOutcome::Ok);
        tracing::info!(target: CHECKPOINT_TARGET, checkpoint_json = %ev.to_json_line());
    });

    let captured_enabled = enabled_targets.lock().unwrap().clone();
    assert_eq!(captured_enabled, vec!["pm_host".to_string()]);

    let text = std::fs::read_to_string(&path).expect("read jsonl");
    let parsed: Value = serde_json::from_str(text.trim()).expect("parse jsonl");
    assert_eq!(parsed["schema"], "pm.checkpoint.v1");
    assert_eq!(parsed["stage"], "enabled.test");
    assert_eq!(parsed["request_id"], "pm-sibling-req-7");
    let _ = std::fs::remove_dir_all(&dir);
}
