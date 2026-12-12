use serde_json::{json, Value};
use std::{fs, io::Write, path::Path, process::Command};
const TRACE: &str = include_str!("../../../../contracts/events/trace.jsonl");
const LEGACY: &str = include_str!("../../../../contracts/events/legacy.jsonl");
fn fixtures() -> std::path::PathBuf {
    std::env::var_os("PM_NATIVE_TEST_DIR")
        .map(|dir| Path::new(&dir).join("fixtures"))
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures"))
}

fn cli_command() -> Command {
    let binary = std::env::var_os("PM_NATIVE_TEST_DIR")
        .map(|dir| Path::new(&dir).join("pm-archive-inspect"))
        .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_pm-archive-inspect")).to_owned());
    Command::new(binary)
}

fn cli(args: &[&str], status: i32) -> Value {
    let o = cli_command().args(args).output().unwrap();
    assert_eq!(
        o.status.code(),
        Some(status),
        "{} {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    if status == 64 {
        Value::Null
    } else {
        serde_json::from_slice(&o.stdout).unwrap()
    }
}
fn input(node: &str, dir: &Path) -> String {
    format!("{node}={}", dir.display())
}
#[test]
fn legacy_cross_service_and_unreadable_are_distinct() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("input");
    fs::write(&file, format!("{LEGACY}{TRACE}")).unwrap();
    let f = input("node", &file);
    let report = cli(
        &[
            "--file",
            &f,
            "--task-id",
            "task-1",
            "--from",
            "2026-01-01T00:00:00Z",
            "--until",
            "2027-01-01T00:00:00Z",
        ],
        0,
    );
    assert_eq!(report["matched_rows"], 7);
    assert_eq!(report["nodes"]["node"]["source_clock_matches"], 1);
    let rows = report["rows"].as_array().unwrap();
    let stages: Vec<_> = rows
        .iter()
        .map(|r| r["event"]["stage"].as_str().unwrap())
        .collect();
    for state in [
        "legacy.checkpoint",
        "worker.claim",
        "worker.complete",
        "job.verified",
        "gateway.receipt",
    ] {
        assert!(stages.contains(&state));
    }
    let first = &rows[0]["event"];
    let trace = format!("sha256:{}", first["trace_id"].as_str().unwrap());
    assert_eq!(
        cli(
            &[
                "--file",
                &f,
                "--trace-id",
                &trace,
                "--request-id",
                "not-found"
            ],
            1
        )["matched_rows"],
        0
    );
    assert_eq!(
        cli(
            &["--node", &input("absent", &tmp.path().join("no-volume"))],
            4
        )["findings"]["io_errors"],
        1
    );
    cli(&["--file", &f, "--from", "2025-02-29T00:00:00Z"], 64);
}
#[test]
fn reconcile_25h_after_rotation_and_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let start = 1_800_000_000_000u64;
    let mut expected = String::new();
    let template: Value = serde_json::from_str(TRACE.lines().next().unwrap()).unwrap();
    for n in 0..1500u64 {
        let t = start + n * 60000;
        let mut row = template.clone();
        let id = format!("{n:064x}");
        row["event_id"] = json!(id);
        row["stored_ms"] = json!(t);
        if n >= 60 {
            expected.push_str(&id);
            expected.push('\n');
        }
        let seq = n / 60 + 1;
        let first = start + (seq - 1) * 3_600_000;
        let path = dir.join(if seq == 25 {
            format!("segment-{seq:020}.open")
        } else {
            format!("segment-{seq:020}-{first}-{}.jsonl", first + 59 * 60000)
        });
        writeln!(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap(),
            "{row}"
        )
        .unwrap();
    }
    let list = dir.join("expected");
    fs::write(&list, expected).unwrap();
    let label = input("node", dir);
    let lower = (start + 3600000).to_string();
    let end = (start + 25 * 3600000).to_string();
    let args = [
        "--node",
        &label,
        "--from",
        &lower,
        "--until",
        &end,
        "--expected-ids",
        list.to_str().unwrap(),
        "--limit",
        "0",
    ];
    let pristine = cli(&args, 0);
    assert_eq!(pristine["unique_matching_ids"], 1440);
    let first = start + 9 * 3600000;
    fs::remove_file(dir.join(format!(
        "segment-00000000000000000010-{first}-{}.jsonl",
        first + 59 * 60000
    )))
    .unwrap();
    let mut replay = template;
    replay["event_id"] = json!(format!("{:064x}", 1499));
    replay["stored_ms"] = json!(start + 1499 * 60000);
    let text = replay.to_string();
    let mut slots = vec![0; 2048 * 2];
    slots[0] = 1;
    slots[1..=text.len()].copy_from_slice(text.as_bytes());
    slots[1 + text.len()] = b'\n';
    fs::write(dir.join("state.reserve"), slots).unwrap();
    let active = dir.join("segment-00000000000000000025.open");
    let mut file = fs::OpenOptions::new().append(true).open(&active).unwrap();
    file.write_all(b"broken\n{\"schema\":\"other\"}\npartial")
        .unwrap();
    let before = fs::metadata(&active).unwrap().len();
    let faulty = cli(&args, 3);
    assert_eq!(faulty["unique_matching_ids"], 1380);
    assert_eq!(faulty["missing_ids"], 60);
    assert_eq!(faulty["findings"]["duplicates"], 1);
    assert_eq!(faulty["findings"]["bad_rows"], 1);
    assert_eq!(faulty["findings"]["unsupported"], 1);
    assert_eq!(faulty["findings"]["torn_tails"], 1);
    assert_eq!(faulty["nodes"]["node"]["gaps"], json!([[10, 10]]));
    assert_eq!(fs::metadata(active).unwrap().len(), before);
}

#[test]
fn legacy_stage_stats_match_the_python_report_before_display_truncation() {
    let root = fixtures().join("stage-stats");
    let file = input("sample", &root.join("input.jsonl"));
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/stage-stats/expected.json")).unwrap();
    let report = cli(&["--file", &file, "--limit", "0", "--stage-stats"], 0);
    assert_eq!(report["stage_stats"], expected);
    assert_eq!(report["rows"], json!([]));
    assert_eq!(report["stage_stats_input"]["v1_rows"], 8);
    assert!(cli(&["--file", &file], 0).get("stage_stats").is_none());
    let filtered = cli(
        &[
            "--file",
            &file,
            "--task-id",
            "synthetic-stats",
            "--from",
            "105",
            "--until",
            "106",
            "--stage-stats",
        ],
        0,
    );
    assert_eq!(
        filtered["stage_stats"],
        json!({"db.tx.error":expected["db.tx.error"]})
    );
}

#[test]
fn legacy_stage_stats_bound_unknown_labels_and_explain_exclusions() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mixed.jsonl");
    let mut row: Value = serde_json::from_str(LEGACY.trim()).unwrap();
    row["stage"] = json!("private-stage-name");
    row["anomaly_flags"] = json!(["private-flag"]);
    let mut invalid = row.clone();
    invalid["elapsed_ms"] = json!("private-value");
    fs::write(&path, format!("{row}\n{invalid}\n{TRACE}")).unwrap();
    let report = cli(&["--file", &input("sample", &path), "--stage-stats"], 0);
    assert_eq!(
        report["stage_stats_input"],
        json!({"v1_rows":1,"normalized_v2_rows_excluded":7,"invalid_latency_rows_excluded":1})
    );
    assert_eq!(
        report["stage_stats"]["other"]["anomaly_flags"],
        json!({"other":1})
    );
    assert!(!report.to_string().contains("private-"));
}

#[test]
fn state_flaps_match_redacted_python_output_before_display_truncation() {
    let file = input("sample", &fixtures().join("flaps/input.jsonl"));
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/flaps/expected.json")).unwrap();
    let report = cli(
        &[
            "--file",
            &file,
            "--state-flaps",
            "--stage-stats",
            "--limit",
            "0",
        ],
        0,
    );
    assert_eq!(report["state_flaps"], expected);
    assert_eq!(
        report["state_flaps_input"],
        json!({"v1_rows":23,"transitions":21,"normalized_v2_rows_excluded":0})
    );
    assert!(report.get("stage_stats").is_some());
    assert_eq!(report["rows"], json!([]));
    assert!(cli(&["--file", &file], 0).get("state_flaps").is_none());
    let subset = cli(
        &[
            "--file",
            &file,
            "--state-flaps",
            "--task-id",
            "fixture-g",
            "--until",
            "13",
        ],
        0,
    );
    assert_eq!(subset["state_flaps"], json!([]));
}

#[test]
fn unknown_states_remain_distinct_and_labels_never_escape() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("fixture");
    let mut file = fs::File::create(&path).unwrap();
    for (ts, after) in ["private-one", "private-two", "private-one", "private-two"]
        .iter()
        .enumerate()
    {
        writeln!(file,"{}",json!({"schema":"pm.checkpoint.v1","service":"pm-host","stage":"mcp.private-stage","node_id":"private-entity","ts_ms":ts,"before_state":"OPEN","after_state":after})).unwrap();
    }
    file.write_all(TRACE.as_bytes()).unwrap();
    let report = cli(&["--file", &input("source", &path), "--state-flaps"], 0);
    assert_eq!(report["state_flaps"][0]["revisits"], 2);
    assert_eq!(
        report["state_flaps"][0]["sequence"],
        json!(["OPEN", "other", "other", "other", "other"])
    );
    assert_eq!(
        report["state_flaps_input"]["normalized_v2_rows_excluded"],
        7
    );
    assert!(!report.to_string().contains("private-"));
}

#[test]
fn safe_waterfalls_match_the_python_projection() {
    let root = fixtures().join("waterfalls");
    let file = input("sample", &root.join("input.jsonl"));
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/waterfalls/expected.json")).unwrap();
    let full = cli(
        &[
            "--file",
            &file,
            "--waterfall-by",
            "request_id",
            "--limit",
            "0",
        ],
        0,
    );
    assert_eq!(full["waterfalls"], expected);
    assert_eq!(full["waterfalls_input"]["without_key"], 1);
    assert!(!full.to_string().contains("private-"));
    assert!(!full.to_string().contains("r-a"));
    let affected = cli(
        &[
            "--file",
            &file,
            "--waterfall-by",
            "request_id",
            "--only-anomalies",
        ],
        0,
    );
    assert_eq!(affected["waterfalls"], json!([expected[0], expected[2]]));
    let filtered = cli(
        &[
            "--file",
            &file,
            "--waterfall-by",
            "job_id",
            "--job-id",
            "synthetic-job",
            "--from",
            "120",
            "--until",
            "140",
        ],
        0,
    );
    assert_eq!(filtered["waterfalls"][0]["hop_count"], 2);
    assert_eq!(filtered["waterfalls"][0]["span_ms"], 10);
    cli(&["--file", &file, "--only-anomalies"], 64);
    cli(&["--file", &file, "--waterfall-by", "source"], 64);
}

#[test]
fn waterfall_bounds_do_not_hide_late_error_flags_or_early_hops() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("data");
    let mut writer = fs::File::create(&file).unwrap();
    for i in (1..=40).rev() {
        writeln!(writer,"{}",json!({"schema":"pm.checkpoint.v1","service":"pm-host","stage":"private-stage","request_id":"private-id","ts_ms":i,"outcome":if i==40{"private-outcome"}else{"ok"},"elapsed_ms":"private-diagnostic","after_state":"private-state","anomaly_flags":if i==1{vec!["private-flag";25]}else{vec![]}})).unwrap();
    }
    for i in 0..130 {
        writeln!(writer,"{}",json!({"schema":"pm.checkpoint.v1","service":"pm-host","stage":"http.request.done","request_id":format!("private-{i}"),"ts_ms":100+i,"outcome":"ok"})).unwrap();
    }
    writer.write_all(TRACE.as_bytes()).unwrap();
    let report = cli(
        &[
            "--file",
            &input("test", &file),
            "--waterfall-by",
            "request_id",
            "--limit",
            "0",
        ],
        0,
    );
    let groups = report["waterfalls"].as_array().unwrap();
    assert_eq!(groups.len(), 10);
    let first = &groups[0];
    assert_eq!(first["hop_count"], 40);
    assert_eq!(first["omitted_hops"], 8);
    assert_eq!(first["hops"][0]["ts_ms"], 1);
    assert_eq!(first["hops"][31]["ts_ms"], 32);
    assert_eq!(first["span_ms"], 39);
    assert_eq!(first["has_error"], true);
    assert_eq!(first["hops"][0]["omitted_flags"], 9);
    assert_eq!(report["waterfalls_input"]["untracked_rows"], 3);
    assert_eq!(report["waterfalls_input"]["undisplayed_groups"], 118);
    assert_eq!(report["waterfalls_input"]["normalized_v2_rows_excluded"], 7);
    assert!(!report.to_string().contains("private-"));
}

#[test]
fn anomalies_match_legacy_evidence_joins_and_severities() {
    let root = fixtures().join("anomalies");
    let file = input("fixture", &root.join("input.jsonl"));
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/anomalies/expected.json")).unwrap();
    let report = cli(&["--file", &file, "--anomalies", "--limit", "0"], 0);
    let a = &report["anomalies"];
    for key in [
        "has_critical",
        "findings",
        "anomaly_counts",
        "pg_codes",
        "broken_hops",
    ] {
        assert_eq!(a[key], expected[key], "{key}");
    }
    assert_eq!(a["broken_hops_total"], 4);
    assert_eq!(a["broken_hops_complete"], true);
    assert!(cli(&["--file", &file], 0).get("anomalies").is_none());
    let flap_fixture = fixtures().join("flaps/input.jsonl");
    assert_eq!(
        cli(
            &["--file", &input("flaps", &flap_fixture), "--anomalies"],
            0
        )["anomalies"]["has_critical"],
        true
    );
}
#[test]
fn incomplete_joins_are_unknown_and_private_flags_are_not_echoed() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("events");
    let file = input("synthetic", &path);
    let mut row: Value = serde_json::from_str(LEGACY.trim()).unwrap();
    row["stage"] = json!("mcp.enqueue.done");
    row["job_id"] = json!("private-job");
    row["after_state"] = json!("QUEUED");
    row["pg_code"] = json!("private-code");
    row["anomaly_flags"] = json!(["private-flag", "slow_stage"]);
    row["outcome"] = json!("error");
    row["detail"] = json!({"replayed":true});
    fs::write(&path, format!("{row}\n{TRACE}")).unwrap();
    let small = cli(&["--file", &file, "--anomalies", "--limit", "0"], 0);
    for (bytes, code) in [(TRACE, 0), ("", 1)] {
        fs::write(&path, bytes).unwrap();
        let report = cli(&["--file", &file, "--anomalies"], code);
        assert!(report["anomalies"]["has_critical"].is_null());
        assert_eq!(report["anomalies"]["broken_hops_complete"], false);
    }
    assert_eq!(small["anomalies"]["has_critical"], false);
    assert_eq!(small["anomalies"]["normalized_v2_rows_excluded"], 7);
    assert!(!small.to_string().contains("private-"));
    row["detail"] = json!({});
    let line = format!("{row}\n");
    fs::write(&path, line.repeat(8193)).unwrap();
    let capped = cli(&["--file", &file, "--anomalies", "--limit", "0"], 0);
    let a = &capped["anomalies"];
    assert_eq!(a["broken_hops_complete"], false);
    assert!(a["has_critical"].is_null());
    assert!(a["broken_hops_total"].is_null());
    assert_eq!(a["untracked_evidence_rows"], 1);
}

#[test]
fn orphan_and_flapping_task_share_one_legacy_report() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("combined.jsonl");
    let mut file = fs::File::create(&path).unwrap();
    let orphan = json!({"schema":"pm.checkpoint.v1","service":"pm-host","ts_ms":1,
        "layer":"data","flow":"prover_mcp","stage":"mcp.enqueue.done","outcome":"ok",
        "job_id":"vj_orphan","node_id":"n_1","lease_epoch":1,"after_state":"QUEUED",
        "elapsed_ms":10.0,"anomaly_flags":["enqueue_no_worker_bridge"],"detail":{"replayed":false}});
    writeln!(file, "{orphan}").unwrap();
    for (ts, before, after) in [
        (2, "ACTIVE", "GOLDBACH_STANDBY"),
        (3, "GOLDBACH_STANDBY", "ACTIVE"),
        (4, "ACTIVE", "GOLDBACH_STANDBY"),
    ] {
        let event = json!({"schema":"pm.checkpoint.v1","service":"goldbach-sync","ts_ms":ts,
            "layer":"sync","flow":"goldbach_sync","stage":"gb.task.transition","outcome":"ok",
            "task_id":"L-osc","before_state":before,"after_state":after,"elapsed_ms":ts+3});
        writeln!(file, "{event}").unwrap();
    }
    drop(file);
    let report = cli(
        &[
            "--file",
            &input("sample", &path),
            "--anomalies",
            "--state-flaps",
            "--limit",
            "0",
        ],
        0,
    );
    assert_eq!(report["matched_rows"], 4);
    let anomalies = &report["anomalies"];
    assert_eq!(anomalies["has_critical"], true);
    assert_eq!(
        anomalies["broken_hops"][0]["kind"],
        "enqueue_without_worker_claim"
    );
    assert!(anomalies["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["check_id"] == "CP-PRV-BRIDGE"));
    let task = hex::encode(Sha256::digest(b"L-osc"));
    assert_eq!(report["state_flaps"][0]["entity_id"], task);
    assert!(!report.to_string().contains("L-osc"));
    let label = input("sample", &path);
    let gated = cli(
        &[
            "--file",
            &label,
            "--fail-on-critical",
            "--state-flaps",
            "--limit",
            "0",
        ],
        2,
    );
    assert_eq!(gated["exit_code"], 2);
    assert_eq!(gated["anomalies"], *anomalies);
    assert_eq!(gated["state_flaps"], report["state_flaps"]);
}

#[test]
fn severity_gate_distinguishes_unknown_from_clean_and_preserves_input_failures() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input");
    let file = input("sample", &path);
    let args = ["--file", &file, "--fail-on-critical"];
    assert_eq!(cli(&args, 4)["exit_code"], 4);
    let clean = json!({"schema":"pm.checkpoint.v1","service":"pm-host","stage":"mcp.test","outcome":"ok","ts_ms":1});
    for (data, status, verdict) in [
        (String::new(), 1, Value::Null),
        (TRACE.to_owned(), 3, Value::Null),
        (format!("{clean}\n"), 0, json!(false)),
        (
            format!(
                "{}bad row\n",
                include_str!("fixtures/anomalies/input.jsonl")
            ),
            3,
            json!(true),
        ),
    ] {
        fs::write(&path, data).unwrap();
        let report = cli(&args, status);
        assert_eq!(report["exit_code"], status);
        assert_eq!(report["anomalies"]["has_critical"], verdict);
    }
    cli(
        &["--file", &file, "--fail-on-critical", "--fail-on-critical"],
        64,
    );
}
