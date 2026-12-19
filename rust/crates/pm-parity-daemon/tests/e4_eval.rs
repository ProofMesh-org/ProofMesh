use pm_parity_daemon::{
    closeout_eval::{archive, verify},
    fsio::sha256_hex,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
const CODE: &str = "0123456789012345678901234567890123456789";
const CONFIG: &str = include_str!("../../../../contracts/closeout/e4_eval_config.json");
const HOLDOUT: &str = include_str!("../../../../contracts/closeout/e4_holdout.json");
struct Case(PathBuf);
fn read(p: &Path) -> Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}
impl Case {
    fn new() -> Self {
        let d = Self(std::env::temp_dir().join(format!(
                "e4-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        fs::create_dir(&d.0).unwrap();
        fs::write(d.p("config"), CONFIG).unwrap();
        fs::write(d.p("holdout"), HOLDOUT).unwrap();
        d
    }
    fn p(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
    fn run(&self, n: &str) -> Value {
        archive(
            &self.p(n),
            &self.p("config"),
            &self.p("holdout"),
            CODE,
            Some(&self.p("cancel")),
        )
        .unwrap()
    }
    fn check(&self) -> Value {
        verify(&self.p("run"), &self.p("config"), &self.p("holdout"), CODE).unwrap()
    }
}
impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn replay_archive_and_independent_tamper_detection() {
    let d = Case::new();
    let m = d.run("run");
    assert_eq!(m, d.run("again"));
    assert_eq!(m["stop_reason"], "completed");
    assert_eq!(m["code_sha"], CODE);
    for k in [
        "input_sha256",
        "output_sha256",
        "report_sha256",
        "holdout_manifest_sha256",
        "config_sha256",
    ] {
        assert_eq!(m[k].as_str().unwrap().len(), 64)
    }
    assert!(m["repro_command"].is_string());
    let a = read(&d.p("run/ablation.json"));
    assert_eq!(a["feedback_off"]["feedback_enabled"], false);
    assert_eq!(a["feedback_on"]["feedback_enabled"], true);
    assert_eq!(a["feedback_off"]["round_count"], 2);
    assert_eq!(a["feedback_on"]["round_count"], 2);
    assert_eq!(
        a["feedback_off"]["round_count"],
        a["feedback_on"]["round_count"]
    );
    assert_eq!(a["feedback_off"]["seed"], a["feedback_on"]["seed"]);
    assert_eq!(a["feedback_off"]["budget"], a["feedback_on"]["budget"]);
    assert_eq!(a["same_round_count"], true);
    assert!(a["feedback_off"]["candidates"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(!a["feedback_on"]["candidates"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_ne!(
        a["feedback_on"]["candidates"],
        a["feedback_off"]["candidates"]
    );
    assert_eq!(a["candidate_sets_differ"], true);
    let usage = read(&d.p("run/usage.json"));
    assert_eq!(usage["ledger"]["records"][1]["actual_missing"], true);
    assert_eq!(usage["ledger"]["records"][1]["actual_usage"], Value::Null);
    assert_eq!(usage["summary"]["actual_totals"]["tokens"], 30);
    assert_eq!(usage["summary"]["estimated_totals"]["tokens"], 86);
    assert_eq!(usage["summary"]["usage_completeness"], "partial");
    let receipt = d.check();
    assert_eq!(receipt["reverification_verdict"], "verified", "{receipt}");
    let mut sealed = read(&d.p("run/archive_manifest.json"));
    assert_eq!(sealed["files"].as_object().unwrap().len(), 6);
    for (name, sha) in sealed["files"].as_object().unwrap() {
        let path = d.p("run").join(name);
        assert_eq!(sha, &sha256_hex(&fs::read(&path).unwrap()));
        let v = read(&path);
        assert_eq!(v["material_class"], "research_reference");
        assert_eq!(v["direct_import"], false);
        assert_eq!(v["schema_version"], 1);
    }
    let path = d.p("run/report.json");
    let mut report = read(&path);
    report["metrics"]["probe"]["rough_control_verdict"] = json!("forged");
    let bytes = serde_json::to_vec_pretty(&report).unwrap();
    sealed["files"]["report.json"] = json!(sha256_hex(&bytes));
    fs::write(path, bytes).unwrap();
    fs::write(d.p("run/archive_manifest.json"), sealed.to_string()).unwrap();
    let fail = d.check();
    assert_eq!(fail["reverification_verdict"], "mismatch");
    assert_eq!(fail["checks"]["metrics"], false);
}

#[test]
fn holdout_fails_before_any_output() {
    let d = Case::new();
    fs::write(d.p("holdout"), HOLDOUT.replace("20110", "20112")).unwrap();
    assert_eq!(
        archive(&d.p("run"), &d.p("config"), &d.p("holdout"), CODE, None)
            .unwrap_err()
            .to_string(),
        "holdout_integrity_mismatch"
    );
    assert!(!d.p("run").exists());
}

#[test]
fn interrupted_runs_keep_usage() {
    for (field, reason, calls) in [
        ("cancel", "cancelled", 0),
        ("max_seconds", "timeout", 0),
        ("max_tokens", "budget_exceeded", 0),
        ("max_cost_micros", "budget_exceeded", 0),
        ("max_calls", "budget_exceeded", 1),
    ] {
        let d = Case::new();
        let mut cfg = read(&d.p("config"));
        match field {
            "cancel" => fs::write(d.p("cancel"), "").unwrap(),
            "max_seconds" => cfg[field] = json!(0),
            _ => cfg["budget"][field] = json!(calls),
        }
        cfg["replay_calls"][0]["actual_usage"] = Value::Null;
        fs::write(d.p("config"), cfg.to_string()).unwrap();
        let m = d.run("run");
        assert_eq!(m["stop_reason"], reason);
        assert!(!m["executed_steps"].as_array().unwrap().is_empty());
        let u = read(&d.p("run/usage.json"));
        assert_eq!(u["summary"]["calls"], calls);
        assert_eq!(u["summary"]["usage_missing_calls"], calls);
        assert_eq!(
            u["summary"]["usage_completeness"],
            if calls == 0 { "none" } else { "missing" }
        );
        assert_eq!(u["summary"]["actual_totals"], Value::Null);
        if calls == 1 {
            assert_eq!(u["summary"]["estimated_totals"]["tokens"], 40)
        }
    }
}

#[test]
fn verify_readonly_does_not_write_receipt_and_ablation_marks_seed_status() {
    let d = Case::new();
    d.run("run");
    let ablation = read(&d.p("run/ablation.json"));
    assert_eq!(ablation["shared_controls"]["deterministic_no_rng"], true);
    assert_eq!(
        ablation["shared_controls"]["seed_status"],
        "provenance_label_only_deterministic_loop"
    );
    assert_eq!(ablation["ablation_valid"], true);
    let ro = pm_parity_daemon::closeout_eval::verify_readonly(
        &d.p("run"),
        &d.p("config"),
        &d.p("holdout"),
        CODE,
    )
    .unwrap();
    assert_eq!(ro["reverification_verdict"], "verified");
    assert!(!d.p("run/reverification.json").exists());
}
