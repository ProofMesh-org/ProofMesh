//! E4 offline replay. Frozen samples never feed the expansion loop.
use crate::{
    engine::lab_json_to_value,
    fsio::{atomic_write, canonical_sha256, sha256_hex},
    usage::{Budget, Ledger, ModelUsageRecord, UsageTracker},
};
use pm_parity_lab::{
    loop_runner::{run_loop, LoopRequest},
    probes::{load_candidate_bytes, run_probe, validate_probe_bounds},
    sieve::{Deadline, MAX_TIMEOUT_SECS},
    DataSplit,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

const FROZEN: &str = "544bfaa99c29a6bce9de16d9b8f3d1d8e9976f2312b904416467410d08137e45";
const MANIFEST: &str = "archive_manifest.json";
const RECEIPT: &str = "reverification.json";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AblationConfig {
    seed: u64,
    rounds: usize,
    budget: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u32,
    context: Value,
    holdout_manifest_sha256: String,
    ablation: AblationConfig,
    max_n: u32,
    max_seconds: u64,
    budget: Budget,
    replay_calls: [ModelUsageRecord; 2],
    material_class: String,
    direct_import: bool,
}

fn artifact(mut v: Value) -> Value {
    v["schema_version"] = json!(1);
    v["material_class"] = json!("research_reference");
    v["direct_import"] = json!(false);
    v
}

struct Archive {
    files: BTreeMap<&'static str, Value>,
    manifest: Value,
}

fn hashes(files: &BTreeMap<&str, Value>) -> Value {
    Value::Object(
        files
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    json!(sha256_hex(&serde_json::to_vec_pretty(v).unwrap())),
                )
            })
            .collect(),
    )
}

fn execute(config: Value, holdout: Value, code: &str, cancel: Option<&Path>) -> Result<Archive> {
    let cfg: Config = serde_json::from_value(config.clone())?;
    let sample = &holdout["sample"];
    if canonical_sha256(&holdout) != FROZEN
        || cfg.holdout_manifest_sha256 != FROZEN
        || canonical_sha256(sample) != holdout["sample_sha256"]
    {
        return Err("holdout_integrity_mismatch".into());
    }
    let ctx = &cfg.context;
    if cfg.schema_version != 1
        || cfg.material_class != "research_reference"
        || cfg.direct_import
        || !(2..=4).contains(&cfg.ablation.rounds)
        || !(1..=256).contains(&cfg.ablation.budget)
        || cfg.max_seconds > MAX_TIMEOUT_SECS
        || ctx["task_id"] != sample["target_task"]
        || ctx["target_node"] != sample["target_node"]
        || ctx["target_version"] != sample["node_version"]
        || ctx["lease_epoch"].as_u64().is_none()
        || [
            "project_id",
            "work_id",
            "member_id",
            "instance_id",
            "event_ref",
        ]
        .iter()
        .any(|k| ctx[k].as_str().is_none_or(|s| s.trim().is_empty()))
    {
        return Err("invalid evaluation configuration".into());
    }
    if cfg
        .replay_calls
        .iter()
        .any(|r| r.estimated_usage.is_none() && r.actual_usage.is_none())
    {
        return Err("unmetered replay call".into());
    }
    let spec = load_candidate_bytes(&serde_json::to_vec(sample)?)?;
    validate_probe_bounds(&spec, cfg.max_n)?;
    let deadline = Deadline::from_secs(cfg.max_seconds);
    let interrupted = || {
        if cancel.is_some_and(Path::exists) {
            Some("cancelled")
        } else if deadline.expired() {
            Some("timeout")
        } else {
            None
        }
    };
    let mut ledger = Ledger::default();
    let mut steps = vec!["freeze_checked"];
    let mut base_request = LoopRequest::reflection_default();
    base_request.rounds = cfg.ablation.rounds;
    base_request.budget = cfg.ablation.budget;
    let mut ablation = artifact(json!({
        "shared_controls": {
            "seed": cfg.ablation.seed,
            "deterministic_no_rng": true,
            "seed_status": "provenance_label_only_deterministic_loop",
            "rounds": base_request.rounds,
            "budget": base_request.budget,
            "target_name": base_request.target_name,
            "max_depth": base_request.max_depth,
            "scan_n": base_request.scan_n,
        }
    }));
    let mut metrics = artifact(json!({"split":"synthetic_holdout","proof_status":"numerical"}));
    let mut sets = Vec::new();
    let mut round_counts = Vec::new();
    let stop = 'run: {
        for (i, call) in cfg.replay_calls.into_iter().enumerate() {
            if let Some(reason) = interrupted() {
                break 'run reason;
            }
            // Replay knows both the reservation and the recorded provider reply.
            let reserve = call
                .estimated_usage
                .or(call.actual_usage)
                .ok_or("unmetered replay call")?;
            if !ledger.can_start(&cfg.budget, reserve) {
                break 'run "budget_exceeded";
            }
            steps.push(if i == 0 { "replay_off" } else { "replay_on" });
            if !ledger.record(call, &cfg.budget) {
                break 'run "budget_exceeded";
            }
            if let Some(reason) = interrupted() {
                break 'run reason;
            }
            let feedback_enabled = i == 1;
            let mut request = base_request.clone();
            request.feedback_enabled = feedback_enabled;
            let report = run_loop(&request)?;
            let candidates: BTreeSet<_> = report
                .rounds
                .iter()
                .flat_map(|r| r.new_items_evaluated.iter().cloned())
                .collect();
            let mode = ["feedback_off", "feedback_on"][i];
            ablation[mode] = json!({
                "feedback_enabled": feedback_enabled,
                "seed": cfg.ablation.seed,
                "budget": request.budget,
                "candidates": candidates,
                "round_count": report.rounds.len(),
                "final_status": report.final_status,
                "loop_sha256": canonical_sha256(&lab_json_to_value(&report.to_json())),
            });
            round_counts.push(report.rounds.len());
            sets.push(candidates);
            steps.push(mode);
        }
        let same_rounds = round_counts.len() == 2
            && round_counts[0] == round_counts[1]
            && round_counts[0] == cfg.ablation.rounds;
        ablation["same_round_count"] = json!(same_rounds);
        ablation["ablation_valid"] = json!(same_rounds);
        ablation["candidate_sets_differ"] = json!(sets[0] != sets[1]);
        if !same_rounds {
            break 'run "invalid_ablation_round_mismatch";
        }
        if let Some(reason) = interrupted() {
            break 'run reason;
        }
        match run_probe(&spec, cfg.max_n, DataSplit::Holdout, &deadline) {
            Ok(probe) => metrics["probe"] = lab_json_to_value(&probe),
            Err(pm_parity_lab::LabError::Timeout(_)) => break 'run "timeout",
            Err(_) if deadline.expired() => break 'run "timeout",
            Err(err) => return Err(err.into()),
        }
        steps.push("holdout_probe");
        interrupted().unwrap_or("completed")
    };
    if ablation.get("ablation_valid").is_none() {
        ablation["same_round_count"] = json!(false);
        ablation["ablation_valid"] = json!(false);
    }
    let usage = artifact(json!({"ledger":ledger,"summary":ledger.summary()}));
    let input = canonical_sha256(&json!([&config, &holdout]));
    let report = artifact(
        json!({"metrics":metrics,"ablation_sha256":canonical_sha256(&ablation),
        "stop_reason":stop,"executed_steps":steps,"context":ctx,"input_sha256":input}),
    );
    let mut manifest = artifact(
        json!({"code_sha":code,"input_sha256":input,"config_sha256":canonical_sha256(&config),
        "holdout_manifest_sha256":FROZEN,"sample_sha256":holdout["sample_sha256"],
        "report_sha256":canonical_sha256(&report),"output_sha256":canonical_sha256(&json!([&report,&ablation,&usage])),
        "context":ctx,"environment_mode":"isolated_local","model_mode":"replay_mock","verifier_mode":"rust_probe_local",
        "stop_reason":stop,"executed_steps":steps,
        "repro_command":r#"cargo run --manifest-path rust/Cargo.toml -p pm-parity-daemon --bin closeout-probe -- --config "$ARCHIVE/config.json" --holdout "$ARCHIVE/holdout.json" --archive-dir "$ARCHIVE/replay""#}),
    );
    let files = BTreeMap::from([
        ("config.json", config),
        ("holdout.json", holdout),
        ("report.json", report),
        ("ablation.json", ablation),
        ("usage.json", usage),
    ]);
    manifest["files"] = hashes(&files);
    Ok(Archive { files, manifest })
}

fn read(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

pub fn archive(
    dir: &Path,
    config: &Path,
    holdout: &Path,
    code: &str,
    cancel: Option<&Path>,
) -> Result<Value> {
    if dir.exists() && dir.read_dir()?.next().is_some() {
        return Err("archive directory must be empty".into());
    }
    let run = execute(
        read(config)?,
        read(holdout).map_err(|_| "holdout_integrity_mismatch")?,
        code,
        cancel,
    )?;
    for (name, v) in run.files {
        atomic_write(&dir.join(name), &serde_json::to_vec_pretty(&v)?)?;
    }
    atomic_write(
        &dir.join(MANIFEST),
        &serde_json::to_vec_pretty(&run.manifest)?,
    )?;
    Ok(run.manifest)
}

/// Reconstruct all artifacts from separately supplied inputs and seal
/// `reverification.json` on the first passing run. Never accept a file list,
/// candidate set, digest or verdict on the archive's authority.
pub fn verify(dir: &Path, config: &Path, holdout: &Path, code: &str) -> Result<Value> {
    verify_inner(dir, config, holdout, code, true)
}

/// Strictly read-only variant of [`verify`]: validates an archive (and any
/// already-sealed `reverification.json`) without creating or modifying files.
pub fn verify_readonly(dir: &Path, config: &Path, holdout: &Path, code: &str) -> Result<Value> {
    verify_inner(dir, config, holdout, code, false)
}

fn verify_inner(
    dir: &Path,
    config: &Path,
    holdout: &Path,
    code: &str,
    seal: bool,
) -> Result<Value> {
    let archived = read(&dir.join(MANIFEST)).unwrap_or(Value::Null);
    let inputs = read(config).unwrap_or(Value::Null);
    let mut receipt = artifact(
        json!({"context":inputs["context"],"reverification_verdict":"mismatch","code_sha":code}),
    );
    let frozen = read(holdout).unwrap_or(Value::Null);
    let mut replay = match execute(inputs, frozen, code, None) {
        Ok(r) => r,
        Err(e) => {
            receipt["error"] = json!(e.to_string());
            return Ok(receipt);
        }
    };
    let mut checks = json!({});
    let mut stored = BTreeMap::new();
    for (name, value) in &replay.files {
        let bytes = fs::read(dir.join(name)).unwrap_or_default();
        checks[name] = json!(bytes == serde_json::to_vec_pretty(value)?);
        stored.insert(*name, serde_json::from_slice(&bytes).unwrap_or(Value::Null));
    }
    let config = &stored["config.json"];
    let holdout = &stored["holdout.json"];
    let report = &stored["report.json"];
    // Bind each comparison to the archived bytes as well as the new run.
    for (field, digest) in [
        ("config_sha256", canonical_sha256(config)),
        ("holdout_manifest_sha256", canonical_sha256(holdout)),
        ("sample_sha256", canonical_sha256(&holdout["sample"])),
        ("input_sha256", canonical_sha256(&json!([config, holdout]))),
        ("report_sha256", canonical_sha256(report)),
        (
            "output_sha256",
            canonical_sha256(&json!([
                report,
                stored["ablation.json"],
                stored["usage.json"]
            ])),
        ),
    ] {
        checks[field] = json!(archived[field] == digest && replay.manifest[field] == digest);
        receipt[field] = replay.manifest[field].clone();
    }
    for field in ["context", "code_sha"] {
        checks[field] = json!(archived[field] == replay.manifest[field]);
    }
    checks["metrics"] = json!(report["metrics"] == replay.files["report.json"]["metrics"]);
    let stored_ablation = &stored["ablation.json"];
    let replay_ablation = &replay.files["ablation.json"];
    checks["ablation_same_rounds"] = json!(
        stored_ablation["same_round_count"] == true
            && replay_ablation["same_round_count"] == true
            && stored_ablation["feedback_off"]["round_count"]
                == stored_ablation["feedback_on"]["round_count"]
            && stored_ablation["feedback_off"]["feedback_enabled"] == false
            && stored_ablation["feedback_on"]["feedback_enabled"] == true
            && stored_ablation["feedback_off"]["seed"] == stored_ablation["feedback_on"]["seed"]
            && stored_ablation["feedback_off"]["budget"]
                == stored_ablation["feedback_on"]["budget"]
    );
    checks["completed"] = json!(
        replay.manifest["stop_reason"] == "completed" && archived["stop_reason"] == "completed"
    );
    // The first successful verification seals the receipt. Later runs must
    // also validate the existing receipt before returning success.
    let sealed = archived["files"].get(RECEIPT).is_some();
    let mut original = archived.clone();
    if let Some(m) = original.get_mut("files").and_then(Value::as_object_mut) {
        m.remove(RECEIPT);
    }
    checks["manifest"] = json!(original == replay.manifest);
    receipt["checks"] = checks.clone();
    if !checks.as_object().unwrap().values().all(|v| v == true) {
        return Ok(receipt);
    }
    receipt["reverification_verdict"] = json!("verified");
    replay.files.insert(RECEIPT, receipt.clone());
    replay.manifest["files"] = hashes(&replay.files);
    let path = dir.join(RECEIPT);
    let bytes = serde_json::to_vec_pretty(&receipt)?;
    if sealed {
        if archived != replay.manifest || fs::read(&path).ok() != Some(bytes) {
            receipt["reverification_verdict"] = json!("mismatch");
            receipt["checks"]["receipt"] = json!(false);
        }
    } else if path.exists() {
        // Recover from a crash between writing `reverification.json` and
        // updating `archive_manifest.json` when the receipt bytes match.
        if fs::read(&path).ok() != Some(bytes) {
            receipt["reverification_verdict"] = json!("mismatch");
            receipt["checks"]["receipt"] = json!(false);
        } else if seal {
            atomic_write(
                &dir.join(MANIFEST),
                &serde_json::to_vec_pretty(&replay.manifest)?,
            )?;
        }
    } else if seal {
        atomic_write(&path, &bytes)?;
        atomic_write(
            &dir.join(MANIFEST),
            &serde_json::to_vec_pretty(&replay.manifest)?,
        )?;
    }
    Ok(receipt)
}
