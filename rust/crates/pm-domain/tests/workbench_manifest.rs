//! Host-side validation of `bench.json` manifests, including the optional
//! delivery-kind `capabilities` extension shared with the workbench-v1
//! configuration component.

use pm_domain::projects::{BenchManifest, ProjectAction};
use serde_json::{json, Value};

fn base() -> Value {
    json!({
        "schema_version": 1,
        "bench_id": "config-demo",
        "display_name": "配置研究台示例",
        "version": "0.1.0",
        "work_kinds": {
            "config_probe": {"label": "config_probe"},
            "config_audit": {"label": "配置审计"}
        },
        "delivery_kinds": {
            "probe_report": {
                "auto_verify_capability": "config-demo:probe-check",
                "auto_accept_on_verify_pass": false
            },
            "audit_note": {
                "auto_verify_capability": "config-demo:audit-check",
                "capabilities": ["config-demo:audit-recheck"],
                "auto_accept_on_verify_pass": false
            }
        }
    })
}

fn check(value: &Value, bench: &str) -> Result<(), String> {
    let manifest: BenchManifest = serde_json::from_value(value.clone()).expect("manifest JSON");
    manifest.validate_for(bench)
}

#[test]
fn accepts_contract_manifest_with_delivery_capabilities() {
    assert_eq!(check(&base(), "config-demo"), Ok(()));
}

#[test]
fn accepts_legacy_minimal_kind_descriptors() {
    let mut value = base();
    value["work_kinds"] = json!({"test": {}});
    value["delivery_kinds"] = json!({"report": {}});
    assert_eq!(check(&value, "config-demo"), Ok(()));

    value["delivery_kinds"] = json!({"report": {"auto_accept_on_verify_pass": false}});
    assert_eq!(check(&value, "config-demo"), Ok(()));

    let binding = json!({"expected_revision": 0, "enabled": true, "manifest": value});
    let action = ProjectAction::Bind(
        "config-demo".into(),
        serde_json::from_value(binding).expect("binding JSON"),
    );
    assert!(action.validate("demo").is_ok());
}

#[test]
fn binding_checks_the_manifest_and_rejects_malformed_capabilities() {
    let mut binding = json!({"expected_revision": 0, "enabled": true, "manifest": base()});
    let bind = |value: &Value| {
        ProjectAction::Bind(
            "config-demo".into(),
            serde_json::from_value(value.clone()).expect("binding JSON"),
        )
        .validate("demo")
    };
    assert!(bind(&binding).is_ok());

    binding["manifest"]["delivery_kinds"]["audit_note"]["capabilities"] =
        json!(["config-demo:audit-check"]);
    assert_eq!(
        bind(&binding).unwrap_err().to_string(),
        "invalid_project_request"
    );

    binding["manifest"] = base();
    binding["manifest"]["delivery_kinds"]["audit_note"]["capabilities"] =
        json!(["config-demo:audit-recheck", "config-demo:audit-recheck"]);
    assert_eq!(
        bind(&binding).unwrap_err().to_string(),
        "invalid_project_request"
    );
}

#[test]
fn accepts_a_zero_patch_version_with_a_nonzero_component() {
    for version in ["0.0.1", "v1", "v1.0.0", "1.0"] {
        let mut value = base();
        value["version"] = json!(version);
        assert_eq!(check(&value, "config-demo"), Ok(()));
    }
}

#[test]
fn rejects_invalid_bench_id() {
    let too_long = "a".repeat(200);
    for bench_id in ["", ".", "..", "bad id", too_long.as_str(), "foo\0bar"] {
        let mut value = base();
        value["bench_id"] = json!(bench_id);
        let error = check(&value, bench_id).unwrap_err();
        assert!(error.contains("invalid bench_id"), "{error}");
    }
}

#[test]
fn rejects_mismatched_bench_id() {
    let error = check(&base(), "other-bench").unwrap_err();
    assert!(error.contains("does not match binding"), "{error}");
}

#[test]
fn rejects_zero_and_non_identifier_versions() {
    for version in ["0", "0.0", "0.0.0", "00.00", "0.", ".0", "0..0", "..."] {
        let mut value = base();
        value["version"] = json!(version);
        let error = check(&value, "config-demo").unwrap_err();
        assert!(error.contains("must not be zero"), "{version}: {error}");
    }
    for version in [
        "",
        ".",
        "..",
        "bad version",
        "1.0.0+build",
        "foo\0bar",
        "x".repeat(129).as_str(),
    ] {
        let mut value = base();
        value["version"] = json!(version);
        let error = check(&value, "config-demo").unwrap_err();
        assert!(error.contains("invalid version"), "{version}: {error}");
    }
}

#[test]
fn validates_optional_work_kind_labels() {
    for label in [
        json!(""),
        json!("   "),
        json!("a\u{7}b"),
        json!("x".repeat(129)),
    ] {
        let mut value = base();
        value["work_kinds"]["config_probe"]["label"] = label;
        let error = check(&value, "config-demo").unwrap_err();
        assert!(error.contains("work_kinds.config_probe.label"), "{error}");
    }
}

#[test]
fn validates_display_names() {
    for name in [
        json!(""),
        json!("   "),
        json!("a\u{7}b"),
        json!("x".repeat(129)),
    ] {
        let mut value = base();
        value["display_name"] = name;
        let error = check(&value, "config-demo").unwrap_err();
        assert!(error.contains("display_name"), "{error}");
    }
}

#[test]
fn rejects_unknown_fields_in_kind_descriptors() {
    let mut value = base();
    value["work_kinds"]["config_probe"]["description"] = json!("not in the contract");
    let error = check(&value, "config-demo").unwrap_err();
    assert!(error.contains("unknown field \"description\""), "{error}");

    let mut value = base();
    value["delivery_kinds"]["audit_note"]["capabilites"] = json!(["config-demo:typo"]);
    let error = check(&value, "config-demo").unwrap_err();
    assert!(error.contains("unknown field \"capabilites\""), "{error}");
}

#[test]
fn rejects_malformed_delivery_capabilities() {
    let too_many: Vec<String> = (0..65).map(|index| format!("bench:cap-{index}")).collect();
    for (label, capabilities) in [
        ("not an array", json!("config-demo:recheck")),
        ("non-string entry", json!(["config-demo:recheck", 7])),
        ("invalid identifier", json!(["bad capability"])),
        (
            "duplicate entry",
            json!(["config-demo:recheck", "config-demo:recheck"]),
        ),
        ("repeats primary", json!(["config-demo:audit-check"])),
        ("too many entries", json!(too_many)),
    ] {
        let mut value = base();
        value["delivery_kinds"]["audit_note"]["capabilities"] = capabilities;
        let error = check(&value, "config-demo").unwrap_err();
        assert!(
            error.contains("delivery_kinds.audit_note.capabilities"),
            "{label}: {error}"
        );
    }

    for primary in [
        json!(7),
        json!("bad capability"),
        json!(["config-demo:audit-check"]),
    ] {
        let mut value = base();
        value["delivery_kinds"]["audit_note"]["auto_verify_capability"] = primary;
        let error = check(&value, "config-demo").unwrap_err();
        assert!(
            error.contains("delivery_kinds.audit_note.auto_verify_capability"),
            "{error}"
        );
    }

    let mut value = base();
    value["delivery_kinds"]["audit_note"]["auto_accept_on_verify_pass"] = json!(true);
    let error = check(&value, "config-demo").unwrap_err();
    assert!(
        error.contains("auto_accept_on_verify_pass: must be false or omitted"),
        "{error}"
    );
}

#[test]
fn top_level_unknown_fields_still_fail_deserialization() {
    let mut value = base();
    value["mode"] = json!("offline");
    let error = serde_json::from_value::<BenchManifest>(value).unwrap_err();
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[test]
fn validates_dispatch_policy_fields_even_when_capabilities_omitted() {
    let mut value = base();
    // `probe_report` omits `capabilities` — validation MUST still run on new fields.
    value["delivery_kinds"]["probe_report"]["dispatch_evidence_levels"] = json!(["numerical"]);
    value["delivery_kinds"]["probe_report"]["require_spec_task_id_match"] = json!(false);
    assert_eq!(check(&value, "config-demo"), Ok(()));

    for bad_levels in [
        json!("numerical"),
        json!([]),
        json!(["numerical", "numerical"]),
        json!(["bad level"]),
        json!((0..17).map(|i| format!("lvl_{i}")).collect::<Vec<_>>()),
    ] {
        let mut bad = base();
        bad["delivery_kinds"]["probe_report"]["dispatch_evidence_levels"] = bad_levels;
        let err = check(&bad, "config-demo").unwrap_err();
        assert!(
            err.contains("delivery_kinds.probe_report.dispatch_evidence_levels"),
            "{err}"
        );
    }

    let mut bad_bool = base();
    bad_bool["delivery_kinds"]["probe_report"]["require_spec_task_id_match"] = json!("false");
    let err = check(&bad_bool, "config-demo").unwrap_err();
    assert!(
        err.contains("delivery_kinds.probe_report.require_spec_task_id_match"),
        "{err}"
    );
}
