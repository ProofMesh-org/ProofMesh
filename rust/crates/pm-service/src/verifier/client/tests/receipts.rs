use super::*;
use crate::verifier::client::formal::{FormalDispatch, PREFIX};

const L1: &str = "fixture-original-pmev-receipt-key-000";
const NEXT: &str = "fixture-rotated-pmev-receipt-key-0000";
const PRIMARY: &str = "fixture-primary-receipt-key-00000000";

fn formal_trusted_config() -> TrustedVerifierConfig {
    TrustedVerifierConfig {
        url: "http://127.0.0.1:8791".into(),
        submit_token: "fixture-submit-00000000000000000000".into(),
        receipt_key: PRIMARY.into(),
        fallback_receipt_keys: vec![],
        pmev_receipt_keys: vec![L1.into(), NEXT.into()],
        worker_id: "*".into(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        required_modules: Default::default(),
        same_host_plans: None,
    }
}

#[test]
fn formal_dispatch_accepts_only_supported_signature_limits() {
    let config = formal_trusted_config();
    let make =
        |limit| FormalDispatch::new("alpha", "center", "canonical", "Reviewer", limit, &config);
    for limit in [16_384, 65_536] {
        assert_eq!(make(limit).unwrap().signature_max_bytes, limit);
    }
    for limit in [0, 16_383, 16_385, 32_768, 65_535, 65_537, usize::MAX] {
        assert!(make(limit).is_err(), "accepted {limit}");
    }
}

#[test]
fn formal_receipt_binds_original_signer_even_after_rotation() {
    let mut config = formal_trusted_config();
    let make = |cfg: &TrustedVerifierConfig| {
        FormalDispatch::new("alpha", "center", "canonical", "Reviewer", 16_384, cfg)
    };
    let pilot = make(&config).unwrap();
    config.fallback_receipt_keys.push(L1.into());
    assert!(make(&config).is_err());
    config.fallback_receipt_keys.clear();
    config.pmev_receipt_keys.clear();
    assert!(make(&config).is_err());
    for (project, cap, submitter) in [
        ("alpha", "lean4:l1", "reviewer"),
        ("alpha", "lean4:l1-draft", "other"),
        ("beta", "lean4:l1", "other"),
    ] {
        let mut request = sample_request();
        request.project_id = project.into();
        request.capability = cap.into();
        let mut payload = json!({});
        pilot.mark(&mut request, &mut payload, submitter);
        assert!(request.request_id.starts_with("pmjob-"));
        assert_eq!(payload, json!({}));
    }
    let mut req = sample_request();
    let mut stored = json!({});
    pilot.mark(&mut req, &mut stored, "prover");
    assert!(req.request_id.starts_with(PREFIX));
    assert_eq!(stored["formal_compute"]["center_id"], "center");
    assert!(!stored.to_string().contains(L1));
    let exhausted = json!({"request": req, "state": "exhausted", "attempts": 2});
    assert!(verify_signed_status_with_pmev_keys(&exhausted, &req, &[PRIMARY], &[L1], "*").is_err());
    let mut valid = serde_json::to_value(&req).unwrap();
    valid["lease_id"] = json!("lease-0000000000000001");
    valid["worker_id"] = json!("canonical");
    valid["epoch"] = json!(2);
    valid["attempt"] = json!(1);
    valid["outcome"] = json!("passed");
    valid["trusted"] = json!(true);
    valid["failure_class"] = Value::Null;
    valid["detail"] = json!("pmev-decision-v1 7b4f60eb-09a7-4d1d-9a29-894cf50f1d74");
    let verify = |body: &Value, key: &str, keys: &[&str]| {
        let view = sign_view(&req, body, key);
        verify_signed_status_with_pmev_keys(&view, &req, &[PRIMARY], keys, "*")
    };
    let rotated = &[NEXT, L1];
    assert!(matches!(
        verify(&valid, L1, rotated),
        Ok(TrustedJobStatus::Completed { verified: true, .. })
    ));
    assert!(verify(&valid, PRIMARY, rotated).is_err());
    assert!(verify(&valid, NEXT, rotated).is_err());
    assert!(verify(&valid, L1, &[NEXT]).is_err());
    for (field, replacement) in [
        ("detail", Value::Null),
        ("detail", json!("pmev-decision-v1 missing")),
        ("worker_id", json!("other")),
        ("attempt", json!(2)),
        ("work_id", json!("other")),
        ("extra", json!("field")),
    ] {
        let mut bad = valid.clone();
        bad[field] = replacement;
        assert!(verify(&bad, L1, rotated).is_err(), "{field}");
    }
    valid["outcome"] = json!("failed");
    valid["failure_class"] = json!("proof_rejected");
    valid["detail"] = json!("pmev-decision-v1 7b4f60eb-09a7-4d1d-9a29-894cf50f1d74\nbad term");
    assert!(matches!(
        verify(&valid, L1, rotated),
        Ok(TrustedJobStatus::Completed {
            verified: false,
            ..
        })
    ));
}

#[test]
fn closure_pass_requires_bound_plan_static_worker_and_artifact_digest() {
    let mut req = sample_request();
    req.capability = "lean4:closure-v1".into();
    let key = "closure-fixture-receipt-secret-0123456789";
    let mut receipt = serde_json::to_value(&req).unwrap();
    receipt["lease_id"] = json!("lease-0000000000000001");
    receipt["worker_id"] = json!("closure-1");
    receipt["epoch"] = json!(1);
    receipt["attempt"] = json!(1);
    receipt["outcome"] = json!("passed");
    receipt["trusted"] = json!(true);
    receipt["detail"] = json!(format!("sha256:{}", "b".repeat(64)));
    let view = sign_view(&req, &receipt, key);
    assert!(matches!(
        verify_signed_status(&view, &req, &[key], "closure-1").unwrap(),
        TrustedJobStatus::Completed { verified: true, .. }
    ));
    assert!(verify_signed_status(&view, &req, &[key], "*").is_err());
    for (field, value) in [
        ("work_version", json!(2)),
        ("content_sha256", json!("c".repeat(64))),
        ("environment_id", json!("other")),
        ("epoch", json!(0)),
    ] {
        let mut stale = receipt.clone();
        stale[field] = value;
        let view = sign_view(&req, &stale, key);
        assert!(verify_signed_status(&view, &req, &[key], "closure-1").is_err());
    }
    for detail in [
        Value::Null,
        json!("sha256:abc"),
        json!(format!("sha256:{}", "z".repeat(64))),
    ] {
        receipt["detail"] = detail;
        let view = sign_view(&req, &receipt, key);
        assert!(matches!(
            verify_signed_status(&view, &req, &[key], "closure-1").unwrap(),
            TrustedJobStatus::Completed {
                verified: false,
                ..
            }
        ));
    }
}

#[test]
fn verifies_signed_receipt_key_rotation_and_rejects_tampering() {
    let req = sample_request();
    let mut receipt = serde_json::to_value(&req).unwrap();
    receipt.as_object_mut().unwrap().extend(
        json!({
            "lease_id": "lease-0000000000000001",
            "worker_id": "trusted-1",
            "epoch": 1,
            "attempt": 1,
            "outcome": "passed",
            "trusted": true
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let key_v1 = "k1-receipt-secret-0123456789abcdef";
    let key_v2 = "k2-receipt-secret-fedcba9876543210";
    let view = sign_view(&req, &receipt, key_v1);

    // Primary key match.
    let status = verify_signed_status(&view, &req, &[key_v1], "trusted-1").unwrap();
    assert!(matches!(
        status,
        TrustedJobStatus::Completed { verified: true, .. }
    ));

    // Rotated key verifies historical receipt via fallback key.
    let status = verify_signed_status(&view, &req, &[key_v2, key_v1], "trusted-1").unwrap();
    assert!(matches!(
        status,
        TrustedJobStatus::Completed { verified: true, .. }
    ));

    // The lab result is authentic execution evidence, not a Lean proof.
    let mut lab = req.clone();
    lab.capability = "sample:experiment".into();
    lab.bench_id = "sample-experiment".into();
    let mut lab_receipt = receipt.clone();
    lab_receipt["capability"] = json!(lab.capability);
    lab_receipt["bench_id"] = json!(lab.bench_id);
    let lab_view = sign_view(&lab, &lab_receipt, key_v1);
    assert!(matches!(
        verify_signed_status(&lab_view, &lab, &[key_v1], "trusted-1").unwrap(),
        TrustedJobStatus::Completed { outcome, verified: false, trusted: true, .. }
            if outcome == "passed"
    ));

    // Wildcard pool mode (`*`) accepts any valid worker_id on L1/L1-glue,
    // while non-L1 capabilities still require an exact worker_id match.
    let mut dynamic_receipt = receipt.clone();
    dynamic_receipt["worker_id"] = json!("draft-402247418ddd");
    let dynamic_view = sign_view(&req, &dynamic_receipt, key_v1);
    assert!(matches!(
        verify_signed_status(&dynamic_view, &req, &[key_v1], "*").unwrap(),
        TrustedJobStatus::Completed {
            verified: true,
            trusted: true,
            ..
        }
    ));
    assert!(verify_signed_status(&lab_view, &lab, &[key_v1], "*").is_err());

    // Unified `lean4:l1-draft` status returns unsigned DraftCompleted and
    // rejects any response that tries to attach a signed receipt.
    let mut draft_req = req.clone();
    draft_req.capability = "lean4:l1-draft".into();
    let draft_view = json!({
        "state": "completed",
        "attempts": 1,
        "request": draft_req,
        "signed": null,
        "draft_result": {
            "outcome": "passed",
            "failure_class": null,
            "detail": null,
            "worker_id": "draft-402247418ddd",
            "trusted": false
        }
    });
    assert_eq!(
        verify_signed_status(&draft_view, &draft_req, &[key_v1], "*").unwrap(),
        TrustedJobStatus::DraftCompleted {
            outcome: "passed".into(),
            failure_class: None,
            detail: None,
            worker_id: Some("draft-402247418ddd".into()),
            peak_rss_mb: None,
        }
    );
    let mut bad_signed_draft = draft_view;
    bad_signed_draft["signed"] = json!({"payload": "{}", "mac": "00"});
    assert!(verify_signed_status(&bad_signed_draft, &draft_req, &[key_v1], "*").is_err());

    // Wrong key, wrong worker, or tampered binding fails closed.
    assert!(verify_signed_status(&view, &req, &[key_v2], "trusted-1").is_err());
    assert!(verify_signed_status(&view, &req, &[key_v1], "other-worker").is_err());

    let mut tampered_receipt = receipt.clone();
    tampered_receipt["content_sha256"] = json!("b".repeat(64));
    let tampered_view = sign_view(&req, &tampered_receipt, key_v1);
    assert!(verify_signed_status(&tampered_view, &req, &[key_v1], "trusted-1").is_err());

    let mut untrusted_pass = receipt.clone();
    untrusted_pass["trusted"] = json!(false);
    let untrusted_view = sign_view(&req, &untrusted_pass, key_v1);
    assert!(verify_signed_status(&untrusted_view, &req, &[key_v1], "trusted-1").is_err());

    for (field, value) in [
        ("lease_id", json!("lease-other")),
        ("lease_id", json!("lease-0000000000000000")),
        ("lease_id", json!("lease-000000000000000A")),
        ("failure_class", json!(true)),
        ("outcome", json!("infra_fault")),
        ("attempt", json!(0)),
    ] {
        let mut invalid = receipt.clone();
        invalid[field] = value;
        let invalid_view = sign_view(&req, &invalid, key_v1);
        assert!(verify_signed_status(&invalid_view, &req, &[key_v1], "trusted-1").is_err());
    }

    // `infra_fault` with `trusted: true` is permitted by pm-verifier-contract and yields `verified: false`.
    let mut infra_receipt = receipt;
    infra_receipt["outcome"] = json!("infra_fault");
    infra_receipt["failure_class"] = json!("environment");
    let infra_view = sign_view(&req, &infra_receipt, key_v1);
    assert!(matches!(
        verify_signed_status(&infra_view, &req, &[key_v1], "trusted-1").unwrap(),
        TrustedJobStatus::Completed {
            verified: false,
            ..
        }
    ));
}

#[test]
fn debug_redacts_verifier_secrets() {
    let cfg = ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: "http://127.0.0.1:8791".into(),
            submit_token: "submit-secret-0123456789abcdef012345".into(),
            receipt_key: "receipt-secret-0123456789abcdef01234".into(),
            fallback_receipt_keys: vec!["old-receipt-secret-0123456789abcdef".into()],
            pmev_receipt_keys: vec!["pmev-receipt-secret-0123456789abcdef".into()],
            worker_id: "worker-1".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(2),
    };
    let rendered = format!("{cfg:?}");
    for secret in [
        "submit-secret-0123456789abcdef012345",
        "receipt-secret-0123456789abcdef01234",
        "old-receipt-secret-0123456789abcdef",
        "pmev-receipt-secret-0123456789abcdef",
    ] {
        assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
    }
    assert!(rendered.contains("[REDACTED]"));
}

#[test]
fn dual_and_multi_pmev_receipt_keys_verify_l1_and_dag_l2_receipts() {
    let primary_key = "primary-receipt-secret-0123456789abc";
    let pmev_l1_key = "pmev-l1-receipt-secret-0123456789abc";
    let pmev_dag_key = "pmev-dag-receipt-secret-0123456789ab";

    // 1) PMEV L1 edge worker receipt signed by `pmev_l1_key` verifies even when
    //    `expected_worker_id` is pinned to `"primary-worker-1"`.
    let l1_req = sample_request();
    let l1_receipt = json!({
        "schema_version": l1_req.schema_version,
        "request_id": l1_req.request_id,
        "project_id": l1_req.project_id,
        "bench_id": l1_req.bench_id,
        "manifest_version": l1_req.manifest_version,
        "work_id": l1_req.work_id,
        "work_version": l1_req.work_version,
        "delivery_id": l1_req.delivery_id,
        "capability": l1_req.capability,
        "environment_id": l1_req.environment_id,
        "content_sha256": l1_req.content_sha256,
        "worker_id": "pmev-edge-worker-07",
        "lease_id": "lease-000000000000002a",
        "epoch": 1,
        "attempt": 1,
        "outcome": "passed",
        "failure_class": Value::Null,
        "trusted": true,
    });
    let l1_view = sign_view(&l1_req, &l1_receipt, pmev_l1_key);
    assert!(verify_signed_status(&l1_view, &l1_req, &[primary_key], "primary-worker-1").is_err());
    let verified_l1 = verify_signed_status_with_pmev_keys(
        &l1_view,
        &l1_req,
        &[primary_key],
        &[pmev_l1_key, pmev_dag_key],
        "primary-worker-1",
    )
    .unwrap();
    assert!(matches!(
        verified_l1,
        TrustedJobStatus::Completed {
            verified: true,
            trusted: true,
            ref outcome,
            ..
        } if outcome == "passed"
    ));

    // 2) PMEV `lean4:dag-l2` root receipt signed by independent `pmev_dag_key`
    //    with `PM_VERIFY_DAG_WORKER_ID = "pmev-dag-center"` verifies cleanly!
    let mut dag_req = sample_request();
    dag_req.capability = "lean4:dag-l2".into();
    let dag_receipt = json!({
        "schema_version": dag_req.schema_version,
        "request_id": dag_req.request_id,
        "project_id": dag_req.project_id,
        "bench_id": dag_req.bench_id,
        "manifest_version": dag_req.manifest_version,
        "work_id": dag_req.work_id,
        "work_version": dag_req.work_version,
        "delivery_id": dag_req.delivery_id,
        "capability": "lean4:dag-l2",
        "environment_id": dag_req.environment_id,
        "content_sha256": dag_req.content_sha256,
        "worker_id": "pmev-dag-center",
        "lease_id": "lease-0000000000000099",
        "epoch": 1,
        "attempt": 1,
        "outcome": "passed",
        "failure_class": Value::Null,
        "trusted": true,
    });
    let dag_view = sign_view(&dag_req, &dag_receipt, pmev_dag_key);
    let verified_dag = verify_signed_status_with_pmev_keys(
        &dag_view,
        &dag_req,
        &[primary_key],
        &[pmev_l1_key, pmev_dag_key],
        "primary-worker-1",
    )
    .unwrap();
    assert!(matches!(
        verified_dag,
        TrustedJobStatus::Completed {
            verified: true,
            trusted: true,
            ref outcome,
            ..
        } if outcome == "passed"
    ));

    // 3) Primary key receipt still enforces exact `expected_worker_id` match when not `*`.
    let forged_primary_worker = sign_view(&l1_req, &l1_receipt, primary_key);
    assert!(verify_signed_status_with_pmev_keys(
        &forged_primary_worker,
        &l1_req,
        &[primary_key],
        &[pmev_l1_key, pmev_dag_key],
        "primary-worker-1",
    )
    .is_err());

    // 4) [F-06]: When ops configures `PM_VERIFY_RECEIPT_KEY` and `PM_PMEV_RECEIPT_KEY` to
    //    the exact same key while `expected_worker_id` is pinned (not `"*"`), PMEV worker IDs
    //    and `lean4:dag-l2` receipts still authenticate under `wildcard_pool`.
    let same_key_dag_view = sign_view(&dag_req, &dag_receipt, primary_key);
    assert!(verify_signed_status_with_pmev_keys(
        &same_key_dag_view,
        &dag_req,
        &[primary_key],
        &[primary_key],
        "primary-worker-1",
    )
    .is_ok());
    assert!(verify_signed_status_with_pmev_keys(
        &same_key_dag_view,
        &dag_req,
        &[primary_key],
        &[],
        "primary-worker-1",
    )
    .is_ok());
    assert!(verify_signed_status_with_pmev_keys(
        &forged_primary_worker,
        &l1_req,
        &[primary_key],
        &[primary_key],
        "primary-worker-1",
    )
    .is_ok());
}
