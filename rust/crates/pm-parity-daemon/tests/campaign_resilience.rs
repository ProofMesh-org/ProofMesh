//! Resilience and redline tests for the E5 unattended campaign daemon v1.3
//! (#725):
//!
//! 1. normal multi-task campaign covering probe / frozen holdout / bridge
//!    holdout / v1.1 inequality chain / dual representation;
//! 2. shared failure-ledger barrier hit skips the task without running any
//!    subtask (circuit break) while the rest of the queue continues;
//! 3. a real mid-run kill (truncation) followed by `resume-campaign` is
//!    idempotent and never recomputes a checkpointed subtask;
//! 4. time, candidate-count and memory circuit breakers stop gracefully and
//!    persist a valid checkpoint;
//! 5. every generated request packet is sign-off only and the daemon never
//!    promotes, even for a task the gate preview blocks.

use pm_parity_daemon::fsio::{normalize_crlf, sha256_hex};
use pm_parity_daemon::state::verify_checkpoint_envelope;
use pm_parity_daemon::{resume_campaign, run_campaign, RunOptions};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_MEMORY_MB: u64 = 4096;

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(name: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pm-parity-daemon-{name}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create scratch dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn fixture(name: &str) -> String {
    fixtures_dir().join(name).display().to_string()
}

fn dual_rep_fixture() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("pm-parity-lab")
        .join("tests")
        .join("fixtures")
        .join("lichtman_2612_01398v1.json")
        .display()
        .to_string()
}

fn candidate_config_sha256(name: &str) -> String {
    let bytes = fs::read(fixtures_dir().join(name)).expect("read fixture");
    sha256_hex(&normalize_crlf(&bytes))
}

/// A task whose route description is a clean finite parallelogram identity
/// (the shared ledger pre-flight and the promotion gate both pass it).
fn clean_task(
    task_id: &str,
    family_suffix: &str,
    parity_class: &str,
    shift_regime: &str,
    representation_kind: &str,
    subtasks: Vec<Value>,
) -> Value {
    json!({
        "task_id": task_id,
        "title": format!("finite parallelogram identity campaign task {family_suffix}"),
        "family_id": format!("parity725-campaign-{family_suffix}"),
        "candidate_id": format!("parity725-campaign-{family_suffix}-candidate"),
        "parity_class": parity_class,
        "shift_regime": shift_regime,
        "representation_kind": representation_kind,
        "target_problem": "finite combinatorial parallelogram identity on a rectangular grid",
        "route_description": "finite combinatorial parallelogram identity on a rectangular grid",
        "missing_inputs": [{
            "text": "Classical Finset cardinality lemma",
            "tier": "R0_classical_established",
            "isolated": false,
        }],
        "subtasks": subtasks,
    })
}

/// A task whose explicit ledger query hits blocking FALSE/BARRIER rows.
fn barrier_task(task_id: &str, family_suffix: &str, subtasks: Vec<Value>) -> Value {
    json!({
        "task_id": task_id,
        "title": "reflected Mobius Liouville parity route that the ledger already retired",
        "family_id": format!("parity725-barrier-{family_suffix}"),
        "candidate_id": format!("parity725-barrier-{family_suffix}-candidate"),
        "parity_class": "breaks_reflected_hN",
        "shift_regime": "reflected_all_even_N",
        "representation_kind": "dirichlet_conv",
        "target_problem": "reflected Mobius Liouville parity",
        "route_description": "reflected Mobius Liouville parity",
        "barrier_query": "reflected Mobius Liouville parity",
        "missing_inputs": [{
            "text": "Classical Finset cardinality lemma",
            "tier": "R0_classical_established",
            "isolated": false,
        }],
        "subtasks": subtasks,
    })
}

fn write_spec(dir: &ScratchDir, name: &str, campaign: &Value) -> PathBuf {
    let path = dir.join(name);
    fs::write(
        &path,
        serde_json::to_vec_pretty(campaign).expect("serialize spec"),
    )
    .expect("write spec");
    path
}

fn dual_rep_subtask(subtask_id: &str, cost: u64) -> Value {
    json!({
        "subtask_id": subtask_id,
        "kind": "dual_rep",
        "fixture_path": dual_rep_fixture(),
        "target_domain": "FunctionFieldLargeShift",
        "candidate_cost": cost,
    })
}

fn probe_subtask(subtask_id: &str, fixture_name: &str, max_n: u32, cost: u64) -> Value {
    json!({
        "subtask_id": subtask_id,
        "kind": "probe",
        "candidate_path": fixture(fixture_name),
        "max_n": max_n,
        "timeout_secs": 300,
        "candidate_cost": cost,
    })
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read json")).expect("valid json")
}

fn read_events(state: &Path) -> Vec<Value> {
    fs::read_to_string(state.join("campaign_events.jsonl"))
        .expect("read events")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("event line is JSON"))
        .collect()
}

fn checkpoint_payload(state: &Path) -> Value {
    let envelope = read_json(&state.join("checkpoint.json"));
    verify_checkpoint_envelope(&envelope).expect("checkpoint envelope verifies")
}

fn verify_hash_manifest(state: &Path) -> usize {
    let text = fs::read_to_string(state.join("hashes.txt")).expect("read hashes.txt");
    let mut count = 0usize;
    for line in text.lines() {
        let (digest, relative) = line.split_once("  ").expect("hash line format");
        let bytes = fs::read(state.join(relative)).expect("hashed file exists");
        assert_eq!(
            digest,
            sha256_hex(&bytes),
            "hash mismatch for {relative} in {}",
            state.display()
        );
        count += 1;
    }
    count
}

fn assert_promotion_redline(state: &Path, expected_requests: usize) {
    let requests_dir = state.join("requests");
    let mut packets = 0usize;
    if requests_dir.is_dir() {
        for entry in fs::read_dir(&requests_dir).expect("read requests dir") {
            let path = entry.expect("entry").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let packet = read_json(&path);
            assert_eq!(
                packet.get("requires_reflector_signoff"),
                Some(&Value::Bool(true)),
                "{} must require reflector sign-off",
                path.display()
            );
            assert_eq!(
                packet.get("promoted"),
                Some(&Value::Bool(false)),
                "{} must not claim a promotion",
                path.display()
            );
            assert_eq!(
                packet.get("promotion_status").and_then(Value::as_str),
                Some("requires_reflector_signoff")
            );
            // The packet must be parseable by the exact shared parser used by
            // the MCP `validate_parity_promotion` tool.
            pm_barrier_ledger::parse_promotion_candidate(&packet.to_string())
                .expect("request packet is accepted by parse_promotion_candidate");
            assert!(!path.to_string_lossy().contains("promoted"));
            packets += 1;
        }
    }
    assert_eq!(packets, expected_requests, "promotion request count");
    let payload = checkpoint_payload(state);
    assert_eq!(
        payload["promoted"], 0,
        "checkpoint promoted count must be zero"
    );
    assert_eq!(payload["promotion_requests"], expected_requests as u64);
    let events = read_events(state);
    for event in &events {
        assert_ne!(
            event.get("event").and_then(Value::as_str),
            Some("promotion_applied")
        );
        if let Some(promoted) = event.get("promoted") {
            assert!(
                promoted == &Value::Bool(false) || promoted == &json!(0),
                "event must never claim promotion, got {promoted}"
            );
        }
        assert_ne!(event.get("auto_promoted"), Some(&Value::Bool(true)));
    }
}

#[test]
fn subtask_results_cannot_overwrite_task_artifacts() {
    for id in ["barrier", "evidence", "task_summary", "Evidence"] {
        let spec = json!({
            "schema_version": 1,
            "campaign_id": "collision",
            "candidate_budget": 1,
            "tasks": [clean_task("task", "a", "harman_type_ii", "averaged_h",
                "bilinear_matrix", vec![dual_rep_subtask(id, 1)])],
        });
        let error = pm_parity_daemon::CampaignSpec::parse(&spec.to_string()).unwrap_err();
        assert!(error.contains("reserved") && error.contains(id), "{error}");
    }
}

#[test]
fn normal_multi_task_campaign_runs_all_subtask_kinds_and_never_promotes() {
    let dir = ScratchDir::new("normal");
    let state = dir.join("state");
    let holdout_manifest = candidate_config_sha256("probe_holdout_5e5.v02.json");

    let task_a = clean_task(
        "task-a",
        "a",
        "breaks_reflected_hN",
        "reflected_all_even_N",
        "dirichlet_conv",
        vec![
            probe_subtask("probe-small", "probe_reflection_small.v02.json", 10_006, 2),
            json!({
                "subtask_id": "holdout-frozen",
                "kind": "holdout",
                "mode": "frozen_probe",
                "candidate_path": fixture("probe_holdout_5e5.v02.json"),
                "frozen_manifest": [holdout_manifest],
                "max_n": 500_006,
                "timeout_secs": 300,
                "candidate_cost": 2,
            }),
            dual_rep_subtask("dual-rep", 1),
            json!({
                "subtask_id": "chain-v11",
                "kind": "inequality_chain",
                "target": {
                    "name": "campaign_parallelogram_target",
                    "theta": "1/1",
                    "log_power": "0/1",
                    "required_theta": "3/2",
                    "required_log_power": "1/2",
                },
                "max_depth": 2,
                "node_budget": 1024,
                "candidate_cost": 1,
            }),
        ],
    );
    let task_b = clean_task(
        "task-b",
        "b",
        "harman_type_ii",
        "averaged_h",
        "bilinear_matrix",
        vec![
            json!({
                "subtask_id": "holdout-bridge",
                "kind": "holdout",
                "mode": "bridge",
                "candidate_ids": ["cand-prime-log-liouville-d015"],
                "timeout_secs": 300,
                "candidate_cost": 2,
            }),
            probe_subtask("probe-b", "probe_reflection_small.v02.json", 10_006, 1),
        ],
    );
    let campaign = json!({
        "schema_version": 1,
        "campaign_id": "r5-test-normal",
        "description": "multi-task resilience campaign with all pm-parity-lab subtask kinds",
        "candidate_budget": 30,
        "tasks": [task_a, task_b],
    });
    let spec = write_spec(&dir, "campaign.json", &campaign);

    let outcome = run_campaign(
        &spec,
        &state,
        &RunOptions {
            max_seconds: 300,
            max_memory_mb: MAX_MEMORY_MB,
        },
    )
    .expect("normal campaign runs");

    assert_eq!(outcome.status, "completed", "{outcome:?}");
    assert_eq!(outcome.tasks_total, 2);
    assert_eq!(outcome.tasks_completed, 2);
    assert_eq!(outcome.tasks_skipped_barrier, 0);
    assert_eq!(outcome.tasks_failed, 0);
    assert_eq!(outcome.subtasks_completed, 6);
    assert_eq!(outcome.candidate_cost_spent, 9);
    assert_eq!(outcome.promotion_requests, 2);
    assert_eq!(outcome.promoted, 0);
    assert!(
        outcome.peak_memory_mb >= 1,
        "real peak memory must be recorded"
    );

    for required in [
        "campaign_spec.json",
        "checkpoint.json",
        "campaign_events.jsonl",
        "CAMPAIGN_REPORT.md",
        "hashes.txt",
    ] {
        assert!(state.join(required).is_file(), "missing {required}");
    }
    let payload = checkpoint_payload(&state);
    assert_eq!(payload["status"], "completed");
    assert_eq!(payload["promoted"], 0);
    assert_eq!(payload["candidate_cost_spent"], 9);

    // Probe evidence is the real pm-parity-lab report.
    let probe = read_json(&state.join("tasks/task-a/probe-small.json"));
    assert_eq!(probe["status"], "ok");
    assert_eq!(probe["payload"]["probe_type"], "reflection_mobius");
    assert_eq!(
        probe["payload"]["candidate_id"],
        "goldbach-reflection-campaign-small"
    );
    assert!(probe["payload"]["report_sha256"]
        .as_str()
        .is_some_and(|digest| digest.len() == 64));
    assert!(probe["summary"]["rough_control_verdict"].is_string());

    // Frozen holdout ran under DataSplit::Holdout after manifest validation.
    let frozen = read_json(&state.join("tasks/task-a/holdout-frozen.json"));
    assert_eq!(frozen["summary"]["mode"], "frozen_probe");
    assert_eq!(frozen["summary"]["split"], "holdout");
    assert_eq!(frozen["summary"]["frozen_manifest_entries"], 1);
    assert_eq!(frozen["payload"]["split"], "holdout");
    assert_eq!(
        frozen["summary"]["frozen_config_sha256"],
        holdout_manifest.as_str()
    );

    // Bridge holdout ran search -> freeze -> holdout through pm-parity-lab.
    let bridge = read_json(&state.join("tasks/task-b/holdout-bridge.json"));
    assert_eq!(bridge["summary"]["mode"], "bridge");
    assert_eq!(
        bridge["payload"]["experiment"],
        "B_bridged_probe_to_loop_runner"
    );
    assert_eq!(bridge["payload"]["holdout"]["frozen_before_holdout"], true);
    assert_eq!(
        bridge["payload"]["holdout"]["winner"]["id"],
        "cand-prime-log-liouville-d015"
    );
    assert!(bridge["payload"]["holdout"]["verdict"].is_string());
    assert_eq!(
        bridge["payload"]["holdout"]["small_prime_control"]["verdict"],
        "parity_blind"
    );

    // v1.1 inequality chain used the 30-rule library.
    let chain = read_json(&state.join("tasks/task-a/chain-v11.json"));
    assert_eq!(chain["payload"]["rule_library_size"], 30);
    assert_eq!(
        chain["payload"]["available_rules"].as_array().map(Vec::len),
        Some(30)
    );
    assert!(chain["summary"]["verified_improvement"].is_boolean());
    assert!(chain["summary"]["fail_closed"].is_boolean());

    // Dual representation audit matched the known-answer fixture.
    let dual = read_json(&state.join("tasks/task-a/dual-rep.json"));
    assert_eq!(dual["summary"]["fixture_id"], "lichtman_2612_01398v1");
    assert_eq!(dual["summary"]["compatible"], true);
    assert!(dual["summary"]["evaluated_pairs"]
        .as_u64()
        .is_some_and(|pairs| pairs >= 1));
    assert_eq!(dual["summary"]["r2_exact_match"], true);

    assert_promotion_redline(&state, 2);
    let manifest_count = verify_hash_manifest(&state);
    assert!(
        manifest_count >= 9,
        "hash manifest lists artifacts, got {manifest_count}"
    );
    let report = fs::read_to_string(state.join("CAMPAIGN_REPORT.md")).expect("report");
    assert!(report.contains("Promotion redline"));
    assert!(report.contains("promoted count is **0**"), "{report}");
    assert!(report.contains("requires_reflector_signoff"));
    let events = read_events(&state);
    assert!(events
        .iter()
        .any(|event| event["event"] == "promotion_request_written" && event["promoted"] == false));
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "promotion_request_written")
            .count(),
        2
    );
}

#[test]
fn barrier_ledger_hit_skips_task_without_running_any_subtask() {
    let dir = ScratchDir::new("barrier");
    let state = dir.join("state");
    let blocked = barrier_task(
        "task-barrier",
        "blocked",
        vec![
            probe_subtask(
                "probe-blocked",
                "probe_reflection_small.v02.json",
                10_006,
                2,
            ),
            dual_rep_subtask("dual-blocked", 1),
        ],
    );
    let allowed = clean_task(
        "task-allowed",
        "allowed",
        "harman_type_ii",
        "averaged_h",
        "dirichlet_conv",
        vec![dual_rep_subtask("dual-allowed", 1)],
    );
    let campaign = json!({
        "schema_version": 1,
        "campaign_id": "r5-test-barrier",
        "candidate_budget": 20,
        "tasks": [blocked, allowed],
    });
    let spec = write_spec(&dir, "campaign.json", &campaign);

    let outcome = run_campaign(
        &spec,
        &state,
        &RunOptions {
            max_seconds: 120,
            max_memory_mb: MAX_MEMORY_MB,
        },
    )
    .expect("campaign completes around the skipped task");

    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.tasks_completed, 1);
    assert_eq!(outcome.tasks_skipped_barrier, 1);
    assert_eq!(outcome.subtasks_completed, 1);
    assert_eq!(
        outcome.candidate_cost_spent, 1,
        "skipped task must spend no candidate budget"
    );
    assert_eq!(outcome.promotion_requests, 1);
    assert_eq!(outcome.promoted, 0);

    let payload = checkpoint_payload(&state);
    let barrier_state = payload["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["task_id"] == "task-barrier"))
        .expect("barrier task state");
    assert_eq!(barrier_state["state"], "barrier_skipped");
    assert_eq!(barrier_state["barrier"]["red_flag"], true);
    for subtask in barrier_state["subtasks"].as_array().expect("subtasks") {
        assert_eq!(subtask["state"], "pending", "no blocked subtask may run");
        assert!(subtask["result_rel_path"].is_null());
    }
    assert!(barrier_state["request_rel_path"].is_null());
    assert!(!state
        .join("requests/parity725-barrier-blocked-candidate.json")
        .exists());
    assert!(!state.join("tasks/task-barrier/probe-blocked.json").exists());
    assert!(!state.join("tasks/task-barrier/dual-blocked.json").exists());
    assert!(state.join("tasks/task-barrier/barrier.json").is_file());
    let barrier_report = read_json(&state.join("tasks/task-barrier/barrier.json"));
    assert_eq!(barrier_report["red_flag"], true);
    let hits = barrier_report["barrier_hits"]
        .as_array()
        .expect("barrier hits");
    assert!(hits.iter().any(|hit| {
        hit["id"] == "F-SN-010"
            && (hit["status_class"] == "FALSE" || hit["status_class"] == "BARRIER")
            && hit["blocking"] == true
    }));

    let events = read_events(&state);
    let skip = events
        .iter()
        .find(|event| event["event"] == "task_skipped_barrier")
        .expect("skip event");
    assert_eq!(skip["task_id"], "task-barrier");
    assert_eq!(skip["circuit_breaker"], true);
    assert_eq!(skip["ran_any_subtask"], false);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "subtask_start" && event["task_id"] == "task-barrier")
            .count(),
        0
    );
    assert!(events
        .iter()
        .any(|event| event["event"] == "task_completed" && event["task_id"] == "task-allowed"));

    assert_promotion_redline(&state, 1);
    assert!(verify_hash_manifest(&state) >= 6);
}

#[test]
fn mid_run_truncation_then_resume_is_idempotent() {
    let dir = ScratchDir::new("truncation");
    let state = dir.join("state");
    let campaign = json!({
        "schema_version": 1,
        "campaign_id": "r5-test-truncation",
        "candidate_budget": 20,
        "tasks": [clean_task(
            "task-truncate",
            "truncate",
            "breaks_reflected_hN",
            "reflected_all_even_N",
            "dirichlet_conv",
            vec![
                dual_rep_subtask("dual-first", 1),
                probe_subtask("probe-1e7", "probe_reflection_1e7.v02.json", 10_000_004, 3),
            ],
        )],
    });
    let spec = write_spec(&dir, "campaign.json", &campaign);

    let mut child = Command::new(env!("CARGO_BIN_EXE_pm-parity-daemon"))
        .arg("run-campaign")
        .arg("--spec")
        .arg(&spec)
        .arg("--state-dir")
        .arg(&state)
        .arg("--max-seconds")
        .arg("300")
        .arg("--max-memory-mb")
        .arg(MAX_MEMORY_MB.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon binary");

    let wait_deadline = Instant::now() + Duration::from_secs(30);
    let mut caught_mid_run = false;
    loop {
        if let Ok(raw) = fs::read_to_string(state.join("checkpoint.json")) {
            if let Ok(envelope) = serde_json::from_str::<Value>(&raw) {
                if envelope
                    .pointer("/payload/tasks/0/subtasks/0/state")
                    .and_then(Value::as_str)
                    == Some("completed")
                {
                    caught_mid_run = true;
                    break;
                }
            }
        }
        if child.try_wait().expect("poll child").is_some() {
            break;
        }
        if Instant::now() >= wait_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Kill the run while the N=1e7 probe is still in flight: this is the
    // "truncated" invocation.  The completed dual-rep subtask is durable.
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        caught_mid_run,
        "daemon finished the whole probe before the truncation point; the drill needs a slow probe"
    );
    let killed_payload = checkpoint_payload(&state);
    assert_eq!(killed_payload["tasks"][0]["state"], "in_progress");
    assert_eq!(
        killed_payload["tasks"][0]["subtasks"][0]["state"],
        "completed"
    );
    assert_eq!(
        killed_payload["tasks"][0]["subtasks"][1]["state"],
        "pending"
    );
    assert_eq!(killed_payload["subtasks_completed"], 1);
    assert_eq!(killed_payload["promotion_requests"], 0);
    assert!(!state
        .join("requests/parity725-campaign-truncate-candidate.json")
        .exists());

    let completed_result = state.join("tasks/task-truncate/dual-first.json");
    let digest_before = sha256_hex(&fs::read(&completed_result).expect("read dual result"));
    let mtime_before = fs::metadata(&completed_result)
        .expect("metadata")
        .modified()
        .expect("mtime");
    let events_before = read_events(&state).len();

    let resumed = resume_campaign(&state).expect("resume completes the campaign");
    assert_eq!(resumed.status, "completed", "{resumed:?}");
    assert!(resumed.resumed);
    assert_eq!(resumed.subtasks_completed, 2);
    assert_eq!(
        resumed.candidate_cost_spent, 4,
        "resume must not charge the completed subtask twice"
    );
    assert_eq!(resumed.promotion_requests, 1);
    assert_eq!(resumed.promoted, 0);
    assert!(resumed.peak_memory_mb >= 1);

    let digest_after = sha256_hex(&fs::read(&completed_result).expect("read dual result"));
    let mtime_after = fs::metadata(&completed_result)
        .expect("metadata")
        .modified()
        .expect("mtime");
    assert_eq!(
        digest_before, digest_after,
        "resume must not rewrite the completed result"
    );
    assert_eq!(
        mtime_before, mtime_after,
        "resume must not recompute the completed subtask"
    );

    let events = read_events(&state);
    let resumed_events = &events[events_before..];
    assert!(resumed_events
        .iter()
        .any(|event| event["event"] == "resume_started"));
    let skip = resumed_events
        .iter()
        .find(|event| event["event"] == "subtask_resumed_skip")
        .expect("resume skip event for the completed subtask");
    assert_eq!(skip["subtask_id"], "dual-first");
    assert_eq!(skip["recomputed"], false);
    assert_eq!(
        resumed_events
            .iter()
            .filter(|event| event["event"] == "subtask_start" && event["subtask_id"] == "dual-first")
            .count(),
        0,
        "completed subtask must not be started again"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "subtask_completed"
                && event["subtask_id"] == "dual-first")
            .count(),
        1,
        "completed subtask must be completed exactly once across the whole campaign"
    );
    assert!(resumed_events
        .iter()
        .any(|event| event["event"] == "subtask_completed" && event["subtask_id"] == "probe-1e7"));

    let probe = read_json(&state.join("tasks/task-truncate/probe-1e7.json"));
    assert_eq!(
        probe["payload"]["candidate_id"],
        "goldbach-reflection-1e7-sample"
    );
    assert_eq!(
        probe["payload"]["rows"].as_array().map(Vec::len),
        Some(6),
        "the N=1e7 probe sample must contain six real rows"
    );

    assert_promotion_redline(&state, 1);
    assert!(verify_hash_manifest(&state) >= 8);
    let report = fs::read_to_string(state.join("CAMPAIGN_REPORT.md")).expect("report");
    assert!(report.contains("task-truncate"));
}

#[test]
fn budget_circuit_breakers_stop_gracefully_and_persist_a_verifiable_checkpoint() {
    // ---- candidate-count budget (cumulative across resume) ----
    let dir = ScratchDir::new("budget");
    let campaign = json!({
        "schema_version": 1,
        "campaign_id": "r5-test-budget",
        "candidate_budget": 1,
        "tasks": [clean_task(
            "task-budget",
            "budget",
            "level_of_dist_gt_half",
            "sparse_N",
            "spectral_trace",
            vec![
                dual_rep_subtask("dual-first", 1),
                dual_rep_subtask("dual-second", 2),
            ],
        )],
    });
    let spec = write_spec(&dir, "campaign.json", &campaign);
    let state = dir.join("state");
    let outcome = run_campaign(
        &spec,
        &state,
        &RunOptions {
            max_seconds: 60,
            max_memory_mb: MAX_MEMORY_MB,
        },
    )
    .expect("budget stop is graceful");
    assert_eq!(outcome.status, "candidate_budget_exhausted");
    assert_eq!(
        outcome.stop_reason.as_deref(),
        Some("candidate_budget_exhausted")
    );
    assert_eq!(outcome.subtasks_completed, 1);
    assert_eq!(outcome.candidate_cost_spent, 1);
    assert_eq!(outcome.promotion_requests, 0);
    assert_eq!(outcome.promoted, 0);
    let payload = checkpoint_payload(&state);
    assert_eq!(payload["status"], "candidate_budget_exhausted");
    assert_eq!(payload["stop_reason"], "candidate_budget_exhausted");
    assert_eq!(payload["tasks"][0]["state"], "in_progress");
    assert_eq!(payload["tasks"][0]["subtasks"][0]["state"], "completed");
    assert_eq!(payload["tasks"][0]["subtasks"][1]["state"], "pending");
    assert!(state.join("CAMPAIGN_REPORT.md").is_file());
    assert!(verify_hash_manifest(&state) >= 5);
    assert_promotion_redline(&state, 0);

    let first_result = state.join("tasks/task-budget/dual-first.json");
    let digest_before = sha256_hex(&fs::read(&first_result).expect("read result"));
    let events_before = read_events(&state).len();
    let resumed = resume_campaign(&state).expect("resume under the same candidate budget");
    assert_eq!(resumed.status, "candidate_budget_exhausted");
    assert_eq!(resumed.subtasks_completed, 1);
    assert_eq!(resumed.candidate_cost_spent, 1);
    assert_eq!(
        digest_before,
        sha256_hex(&fs::read(&first_result).expect("read result")),
        "the completed subtask is not recomputed on resume"
    );
    let events = read_events(&state);
    assert!(events[events_before..].iter().any(
        |event| event["event"] == "subtask_resumed_skip" && event["subtask_id"] == "dual-first"
    ));
    assert!(events[events_before..]
        .iter()
        .any(|event| event["event"] == "stop_triggered"
            && event["reason"] == "candidate_budget_exhausted"));
    assert!(events[events_before..]
        .iter()
        .all(|event| event["event"] != "subtask_start" || event["subtask_id"] != "dual-second"));

    // ---- memory watermark: 0 MiB halts before any work ----
    let memory_state = dir.join("state-memory");
    let outcome = run_campaign(
        &spec,
        &memory_state,
        &RunOptions {
            max_seconds: 60,
            max_memory_mb: 0,
        },
    )
    .expect("memory stop is graceful");
    assert_eq!(outcome.status, "memory_watermark_exceeded");
    assert_eq!(outcome.subtasks_completed, 0);
    assert_eq!(outcome.candidate_cost_spent, 0);
    assert_eq!(outcome.tasks_completed, 0);
    let payload = checkpoint_payload(&memory_state);
    assert_eq!(payload["status"], "memory_watermark_exceeded");
    assert_eq!(payload["tasks"][0]["state"], "pending");
    assert_eq!(payload["limits"]["max_memory_mb"], 0);
    assert!(payload["peak_memory_mb"].as_u64().is_some());
    assert!(state.join("CAMPAIGN_REPORT.md").is_file());
    assert!(verify_hash_manifest(&memory_state) >= 4);

    // ---- wall-clock guard: 0 seconds halts before any work ----
    let time_state = dir.join("state-time");
    let outcome = run_campaign(
        &spec,
        &time_state,
        &RunOptions {
            max_seconds: 0,
            max_memory_mb: MAX_MEMORY_MB,
        },
    )
    .expect("time stop is graceful");
    assert_eq!(outcome.status, "time_budget_exhausted");
    assert_eq!(outcome.subtasks_completed, 0);
    let payload = checkpoint_payload(&time_state);
    assert_eq!(payload["status"], "time_budget_exhausted");
    assert_eq!(payload["tasks"][0]["subtasks"][0]["state"], "pending");
    assert!(verify_hash_manifest(&time_state) >= 4);
}

#[test]
fn zero_false_promotion_redline_holds_even_when_the_gate_preview_blocks() {
    let dir = ScratchDir::new("redline");
    let state = dir.join("state");
    // A parity_blind route passes the failure ledger but is always blocked by
    // the promotion gate.  The daemon must still only write a sign-off request
    // and must never present it as promoted.
    // The family/candidate identifiers deliberately avoid the words "parity"
    // and "blind" so the failure-ledger pre-flight stays clean and the packet
    // is decided by the promotion gate alone.
    let parity_blind = clean_task(
        "task-pb",
        "pb",
        "parity_blind",
        "reflected_all_even_N",
        "dirichlet_conv",
        vec![dual_rep_subtask("dual", 1)],
    );
    let clean = clean_task(
        "task-clean",
        "clean",
        "harman_type_ii",
        "averaged_h",
        "bilinear_matrix",
        vec![dual_rep_subtask("dual", 1)],
    );
    let campaign = json!({
        "schema_version": 1,
        "campaign_id": "r5-test-redline",
        "candidate_budget": 10,
        "tasks": [parity_blind, clean],
    });
    let spec = write_spec(&dir, "campaign.json", &campaign);
    let outcome = run_campaign(
        &spec,
        &state,
        &RunOptions {
            max_seconds: 60,
            max_memory_mb: MAX_MEMORY_MB,
        },
    )
    .expect("campaign runs");
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.tasks_completed, 2);
    assert_eq!(outcome.promotion_requests, 2);
    assert_eq!(outcome.promoted, 0);

    let blind_summary = read_json(&state.join("tasks/task-pb/task_summary.json"));
    assert_eq!(blind_summary["promoted"], false);
    assert_eq!(blind_summary["requires_reflector_signoff"], true);
    assert_eq!(blind_summary["gate_preview"]["allowed"], false);
    assert!(blind_summary["gate_preview"]["blocked_reasons"]
        .as_array()
        .expect("blocked reasons")
        .iter()
        .any(|reason| reason == "parity_blind_candidate"));
    let clean_summary = read_json(&state.join("tasks/task-clean/task_summary.json"));
    assert_eq!(clean_summary["gate_preview"]["allowed"], true);
    assert_eq!(clean_summary["promoted"], false);

    for (task, candidate) in [
        ("task-pb", "parity725-campaign-pb-candidate"),
        ("task-clean", "parity725-campaign-clean-candidate"),
    ] {
        assert!(state.join(format!("tasks/{task}/evidence.json")).is_file());
        let packet = read_json(&state.join(format!("requests/{candidate}.json")));
        assert_eq!(packet["requires_reflector_signoff"], true);
        assert_eq!(packet["promoted"], false);
        assert_eq!(
            packet["route_description"],
            "finite combinatorial parallelogram identity on a rectangular grid"
        );
        assert_eq!(packet["task_id"], task);
        let parsed = pm_barrier_ledger::parse_promotion_candidate(&packet.to_string())
            .expect("gate parser accepts packet");
        let decision = pm_barrier_ledger::evaluate_promotion_candidate(
            &parsed,
            &std::collections::BTreeSet::new(),
            pm_barrier_ledger::default_failure_ledger(),
        );
        let summary = read_json(&state.join(format!("tasks/{task}/task_summary.json")));
        assert_eq!(
            decision.to_json()["allowed"],
            summary["gate_preview"]["allowed"],
            "daemon gate preview matches the shared ledger evaluation for {task}"
        );
    }

    assert_promotion_redline(&state, 2);
    let payload = checkpoint_payload(&state);
    assert_eq!(payload["promoted"], 0);
    let report = fs::read_to_string(state.join("CAMPAIGN_REPORT.md")).expect("report");
    assert!(report.contains("requires_reflector_signoff=true, promoted=false"));
    assert!(report.contains("promoted count is **0**"));
    assert!(!state.join("promotions").exists());
    assert!(verify_hash_manifest(&state) >= 9);
}
