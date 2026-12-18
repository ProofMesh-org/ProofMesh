//! #725 Closeout A — real parity probe calibration, feedback and ablation.
//!
//! Reuses `pm-parity-lab` probes/loop_runner; no new math engine, no model,
//! no writes to the original calibration fixtures. All outputs are research
//! references (`proof_status=numerical`), never Lean proofs or imports.

use pm_parity_daemon::engine::lab_json_to_value;
use pm_parity_lab::loop_runner::{run_loop, LoopRequest};
use pm_parity_lab::probes::{load_candidate_bytes, load_candidate_file, run_probe};
use pm_parity_lab::sieve::Deadline;
use pm_parity_lab::DataSplit;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha_bytes(bytes: &[u8]) -> String {
    to_hex(&Sha256::digest(bytes))
}

fn json_hash(value: &Value) -> String {
    sha_bytes(&serde_json::to_vec(value).unwrap_or_default())
}

fn args() -> Result<(PathBuf, PathBuf, PathBuf, u32, u64), String> {
    let mut baseline = None;
    let mut balanced = None;
    let mut out = None;
    let mut max_n = 1_000_000u32;
    let mut max_seconds = 180u64;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--baseline" => baseline = Some(PathBuf::from(value()?)),
            "--balanced" => balanced = Some(PathBuf::from(value()?)),
            "--out-dir" => out = Some(PathBuf::from(value()?)),
            "--max-n" => max_n = value()?.parse().map_err(|_| "--max-n integer")?,
            "--max-seconds" => {
                max_seconds = value()?.parse().map_err(|_| "--max-seconds integer")?
            }
            "-h" | "--help" => {
                println!("usage: closeout-probe --baseline baseline.json --balanced balanced.json --out-dir DIR [--max-n 1000000] [--max-seconds 180]\n       closeout-probe --config FILE --holdout FILE (--archive-dir DIR [--cancel-file FILE] | --verify-archive DIR) [--code-sha SHA]");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok((
        baseline.ok_or("--baseline required")?,
        balanced.ok_or("--balanced required")?,
        out.ok_or("--out-dir required")?,
        max_n,
        max_seconds,
    ))
}

fn run_one(path: &Path, max_n: u32, deadline: &Deadline) -> Result<Value, String> {
    let spec = load_candidate_file(path).map_err(|e| e.to_string())?;
    let report =
        run_probe(&spec, max_n, DataSplit::Explore, deadline).map_err(|e| e.to_string())?;
    Ok(lab_json_to_value(&report))
}

fn group_counts(report: &Value) -> BTreeMap<String, u64> {
    report["residue_mod_6_groups"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v["count"].as_u64().map(|n| (k.clone(), n)))
                .collect()
        })
        .unwrap_or_default()
}

// Both arms get six fresh samples. Cover each even residue once, then
// minimize cumulative imbalance, using round-one counts only in the ON arm.
fn round_two(baseline: &Value, feedback: Option<&Value>, max_n: u32) -> Result<Value, String> {
    let counts = feedback.map(group_counts).unwrap_or_default();
    let classes = [0u32, 2, 4];
    let mut quotas = [1usize; 3];
    for _ in 0..3 {
        let i = (0..3)
            .min_by_key(|&i| {
                counts.get(&classes[i].to_string()).copied().unwrap_or(0) + quotas[i] as u64
            })
            .unwrap();
        quotas[i] += 1;
    }
    let original = baseline["even_n"].as_array().ok_or("missing even_n")?;
    let mut selected = Vec::new();
    for n in (10_000..=max_n).step_by(2) {
        let quota = &mut quotas[((n % 6) / 2) as usize];
        if *quota > 0 && !original.iter().any(|v| v.as_u64() == Some(u64::from(n))) {
            selected.push(n);
            *quota -= 1;
            if selected.len() == 6 {
                break;
            }
        }
    }
    if selected.len() != 6 {
        return Err(format!(
            "round two needs six fresh samples within max_n={max_n}; found {}",
            selected.len()
        ));
    }
    let mut candidate = baseline.clone();
    candidate["id"] = json!(if feedback.is_some() {
        "goldbach-reflection-feedback-g2"
    } else {
        "goldbach-reflection-control-g2"
    });
    candidate["even_n"] = json!(selected);
    candidate["statement"] =
        json!("Round two residue coverage diagnostic, numerical reference only.");
    Ok(candidate)
}

#[test]
fn observed_imbalance_changes_sampling_at_fixed_budget() {
    let base = json!({"even_n":[10000]});
    let report = json!({"residue_mod_6_groups":{"0":{"count":3},"2":{"count":1},"4":{"count":4}}});
    let on = round_two(&base, Some(&report), 11000).unwrap();
    let off = round_two(&base, None, 11000).unwrap();
    for arm in [&on, &off] {
        let points = arm["even_n"].as_array().unwrap();
        assert_eq!(points.len(), 6);
        assert!(!points.contains(&json!(10000)));
    }
    let count = |arm: &Value| {
        arm["even_n"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n.as_u64().unwrap() % 6 == 2)
            .count()
    };
    assert!(count(&on) > count(&off));
    assert!(round_two(&base, None, 10002).is_err());
}

fn loop_summary(request: &LoopRequest) -> Result<Value, String> {
    let report = run_loop(request).map_err(|e| e.to_string())?;
    let value = lab_json_to_value(&report.to_json());
    Ok(value)
}

fn is_e4_invocation() -> bool {
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" | "--verify-archive" | "--archive-dir" | "--holdout" => return true,
            "--baseline" | "--balanced" | "--out-dir" | "--max-n" | "--max-seconds"
            | "--cancel-file" | "--code-sha" => {
                let _ = it.next();
            }
            _ => {}
        }
    }
    false
}

fn main() -> ExitCode {
    if is_e4_invocation() {
        return match e4() {
            Ok(v) => {
                println!("{}", serde_json::to_string_pretty(&v).unwrap());
                if v["stop_reason"] == "completed" || v["reverification_verdict"] == "verified" {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(e) => {
                eprintln!("closeout-probe: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let result = (|| -> Result<Value, String> {
        let (baseline_path, balanced_path, out_dir, max_n, max_seconds) = args()?;
        std::fs::create_dir_all(&out_dir).map_err(|e| format!("out dir: {e}"))?;
        let deadline = Deadline::from_secs(max_seconds);
        let baseline_bytes =
            std::fs::read(&baseline_path).map_err(|e| format!("baseline read: {e}"))?;
        let balanced_bytes =
            std::fs::read(&balanced_path).map_err(|e| format!("balanced read: {e}"))?;
        // Freeze input copies under the new output directory; originals are
        // never modified.
        std::fs::write(out_dir.join("baseline.input.json"), &baseline_bytes)
            .map_err(|e| e.to_string())?;
        std::fs::write(out_dir.join("balanced.input.json"), &balanced_bytes)
            .map_err(|e| e.to_string())?;
        let baseline_serde: Value =
            serde_json::from_slice(&baseline_bytes).map_err(|e| e.to_string())?;
        let base_report = run_one(&baseline_path, max_n, &deadline)?;
        let balanced_report = run_one(&balanced_path, max_n, &deadline)?;
        let base_verdict = base_report["rough_control_verdict"].as_str().unwrap_or("");
        let balanced_verdict = balanced_report["rough_control_verdict"]
            .as_str()
            .unwrap_or("");
        let base_groups = group_counts(&base_report);
        let balanced_groups = group_counts(&balanced_report);
        let base_calibration_ok = base_verdict == "negative_finding"
            && base_groups.get("0") == Some(&3)
            && base_groups.get("2") == Some(&1)
            && base_groups.get("4") == Some(&4);
        let balanced_calibration_ok = balanced_verdict == "negative_finding"
            && balanced_groups.get("0") == Some(&4)
            && balanced_groups.get("2") == Some(&4)
            && balanced_groups.get("4") == Some(&4);
        std::fs::write(
            out_dir.join("baseline.report.json"),
            serde_json::to_vec_pretty(&base_report).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(
            out_dir.join("balanced.report.json"),
            serde_json::to_vec_pretty(&balanced_report).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        // Feedback ON: round-1 coverage imbalance generates a new probe input.
        let feedback_candidate = round_two(&baseline_serde, Some(&base_report), max_n)?;
        let control = round_two(&baseline_serde, None, max_n)?;
        let control_bytes = serde_json::to_vec_pretty(&control).map_err(|e| e.to_string())?;
        let control_spec = load_candidate_bytes(&control_bytes).map_err(|e| e.to_string())?;
        let control_report = lab_json_to_value(
            &run_probe(&control_spec, max_n, DataSplit::Explore, &deadline)
                .map_err(|e| e.to_string())?,
        );
        std::fs::write(out_dir.join("control_round2.input.json"), control_bytes)
            .map_err(|e| e.to_string())?;
        std::fs::write(
            out_dir.join("control_round2.report.json"),
            serde_json::to_vec_pretty(&control_report).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let feedback_bytes =
            serde_json::to_vec_pretty(&feedback_candidate).map_err(|e| e.to_string())?;
        std::fs::write(out_dir.join("feedback_round2.input.json"), &feedback_bytes)
            .map_err(|e| e.to_string())?;
        let feedback_spec = load_candidate_bytes(&feedback_bytes).map_err(|e| e.to_string())?;
        let feedback_json = run_probe(&feedback_spec, max_n, DataSplit::Explore, &deadline)
            .map_err(|e| e.to_string())?;
        let feedback_report = lab_json_to_value(&feedback_json);
        std::fs::write(
            out_dir.join("feedback_round2.report.json"),
            serde_json::to_vec_pretty(&feedback_report).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let feedback_diff = json!({
            "feedback_off_even_n": control["even_n"],
            "feedback_on_even_n": feedback_candidate["even_n"],
            "feedback_off_groups": group_counts(&control_report),
            "feedback_on_groups": group_counts(&feedback_report),
            "feedback_off_verdict": control_report["rough_control_verdict"],
            "feedback_on_verdict": feedback_report["rough_control_verdict"],
            "feedback_off_report_sha256": control_report["report_sha256"],
            "feedback_on_report_sha256": feedback_report["report_sha256"],
        });

        // Existing search/gate loop: reflection_default runs 2 rounds. Keep the
        // same round count and toggle only `feedback_enabled` for the ablation.
        let request_on = LoopRequest::reflection_default();
        let mut request_off = LoopRequest::reflection_default();
        request_off.feedback_enabled = false;
        let loop_on = loop_summary(&request_on)?;
        let loop_off = loop_summary(&request_off)?;
        let loop_on_rounds = loop_on["rounds"].as_array().cloned().unwrap_or_default();
        let loop_off_rounds = loop_off["rounds"].as_array().cloned().unwrap_or_default();
        let candidates = |rounds: &[Value]| {
            rounds
                .iter()
                .flat_map(|r| r["new_items_evaluated"].as_array().into_iter().flatten())
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<std::collections::BTreeSet<_>>()
        };
        let sets_differ = candidates(&loop_on_rounds) != candidates(&loop_off_rounds);
        let loop_diff = json!({
            "feedback_on_final_status": loop_on["final_status"],
            "feedback_off_final_status": loop_off["final_status"],
            "feedback_on_round_count": loop_on_rounds.len(),
            "feedback_off_round_count": loop_off_rounds.len(),
            "feedback_on_round1_failure_constraints": loop_on_rounds.first().map(|r| r["failure_constraints"].clone()),
            "feedback_on_round2_new_items": loop_on_rounds.get(1).map(|r| r["new_items_evaluated"].clone()),
            "feedback_off_round1_gate": loop_off_rounds.first().map(|r| r["gate"].clone()),
            "feedback_on_round2_gate": loop_on_rounds.get(1).map(|r| r["gate"].clone()),
            "candidate_sets_differ": sets_differ,
            "deterministic_replay_equal": loop_summary(&LoopRequest::reflection_default())? == loop_on,
            "loop_on": loop_on,
            "loop_off": loop_off,
        });
        std::fs::write(
            out_dir.join("loop_feedback_on.json"),
            serde_json::to_vec_pretty(&loop_on).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        std::fs::write(
            out_dir.join("loop_feedback_off.json"),
            serde_json::to_vec_pretty(&loop_off).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let summary = json!({
            "schema_version": 1,
            "kind": "closeout_a_probe_calibration_and_feedback",
            "read_only_originals": true,
            "max_n": max_n,
            "baseline": {
                "input_sha256": sha_bytes(&baseline_bytes),
                "config_sha256": base_report["candidate_sha256"],
                "report_sha256": base_report["report_sha256"],
                "verdict": base_verdict,
                "groups": base_groups,
                "calibration_ok": base_calibration_ok,
            },
            "balanced": {
                "input_sha256": sha_bytes(&balanced_bytes),
                "config_sha256": balanced_report["candidate_sha256"],
                "report_sha256": balanced_report["report_sha256"],
                "verdict": balanced_verdict,
                "groups": balanced_groups,
                "calibration_ok": balanced_calibration_ok,
            },
            "feedback_diff": feedback_diff,
            "feedback_on": {
                "input_sha256": sha_bytes(&std::fs::read(out_dir.join("feedback_round2.input.json")).unwrap_or_default()),
                "config_sha256": feedback_report["candidate_sha256"],
                "report_sha256": feedback_report["report_sha256"],
                "verdict": feedback_report["rough_control_verdict"],
                "groups": group_counts(&feedback_report),
            },
            "loop_diff": loop_diff,
            "ablation_summary": {
                "feedback_off_new_items": loop_off_rounds.get(1).and_then(|r| r["new_items_evaluated"].as_array()).map(|a| a.len()).unwrap_or(0),
                "feedback_on_new_items": loop_on_rounds.get(1).and_then(|r| r["new_items_evaluated"].as_array()).map(|a| a.len()).unwrap_or(0),
                "candidate_sets_differ": sets_differ,
                "deterministic_replay_equal": loop_diff["deterministic_replay_equal"],
            },
            "normalized_digests": {
                "baseline_report_sha256": base_report["report_sha256"],
                "balanced_report_sha256": balanced_report["report_sha256"],
                "feedback_report_sha256": feedback_report["report_sha256"],
                "raw_files": {
                    "baseline.input.json": sha_bytes(&baseline_bytes),
                    "balanced.input.json": sha_bytes(&balanced_bytes),
                    "feedback_round2.input.json": sha_bytes(&feedback_bytes),
                }
            },
            "notes": [
                "Calibration fixtures are already-seen samples, not blind tests.",
                "Both probes are numerical/negative_finding research references; no Lean proof is claimed.",
                "Historical target fields are provenance labels only; no Host/network write is performed by this command."
            ]
        });
        std::fs::write(
            out_dir.join("probe_summary.json"),
            serde_json::to_vec_pretty(&summary).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        // Keep the raw report format alongside JSON summary for audit.
        let _ = json_hash;
        Ok(summary)
    })();
    match result {
        Ok(summary) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&summary).unwrap_or_else(|_| "{}".into())
            );
            let ok = summary["baseline"]["calibration_ok"] == true
                && summary["balanced"]["calibration_ok"] == true;
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("closeout-probe: {error}");
            ExitCode::FAILURE
        }
    }
}

fn e4() -> Result<Value, Box<dyn std::error::Error>> {
    use pm_parity_daemon::closeout_eval::{archive, verify};
    let mut flags = BTreeMap::new();
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        if !matches!(
            flag.as_str(),
            "--config"
                | "--holdout"
                | "--archive-dir"
                | "--verify-archive"
                | "--cancel-file"
                | "--code-sha"
        ) || flags
            .insert(flag, args.next().ok_or("missing value")?)
            .is_some()
        {
            return Err("unknown or repeated option".into());
        }
    }
    let config = Path::new(flags.get("--config").ok_or("--config required")?);
    let holdout = Path::new(flags.get("--holdout").ok_or("--holdout required")?);
    let code = match flags.get("--code-sha") {
        Some(v) => v.clone(),
        None => {
            let out = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .output()?;
            if !out.status.success() {
                return Err("git rev-parse HEAD failed; pass --code-sha".into());
            }
            String::from_utf8(out.stdout)?.trim().to_owned()
        }
    };
    if code.len() != 40
        || !code
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("full 40-char lowercase hex code SHA required".into());
    }
    match (flags.get("--archive-dir"), flags.get("--verify-archive")) {
        (Some(dir), None) => archive(
            Path::new(dir),
            config,
            holdout,
            &code,
            flags.get("--cancel-file").map(Path::new),
        ),
        (None, Some(dir)) if !flags.contains_key("--cancel-file") => {
            verify(Path::new(dir), config, holdout, &code)
        }
        _ => Err("choose --archive-dir DIR [--cancel-file FILE] or --verify-archive DIR".into()),
    }
}
