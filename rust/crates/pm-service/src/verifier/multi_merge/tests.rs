use super::{sign_multi_merge_receipt, verify_multi_merge_receipt};
use pm_domain::MultiMergeReceiptPayload;

fn sample_payload() -> MultiMergeReceiptPayload {
    MultiMergeReceiptPayload {
        schema_version: 1,
        task_id: "L-erdos-p1186".into(),
        merge_version: 2,
        module_name: "Conjectures.Erdos.P1186".into(),
        frozen_statement_sha256: "a".repeat(64),
        manifest_sha256: "b".repeat(64),
        node_count: 31,
        total_source_bytes: 2_100_000,
        outcome: "passed".into(),
        failure_class: None,
        axioms: vec!["Classical.choice".into(), "propext".into()],
        toolchain: "leanprover/lean4:v4.36.0".into(),
        baseline_manifest_sha256: "c".repeat(64),
        worker_id: "xupt-lake-merge-01".into(),
        elapsed_ms: 42_500,
        detail: None,
        artifact_uri: None,
    }
}

#[test]
fn receipt_sign_verify_and_tamper_rejection() {
    let key = "0123456789abcdef0123456789abcdef";
    let old_key = "fedcba9876543210fedcba9876543210";
    let payload = sample_payload();

    let signed = sign_multi_merge_receipt(&payload, key).unwrap();
    assert_eq!(
        verify_multi_merge_receipt(&signed, key, &[]).unwrap(),
        payload
    );

    // Fallback rotation key works.
    let rotated = sign_multi_merge_receipt(&payload, old_key).unwrap();
    assert_eq!(
        verify_multi_merge_receipt(&rotated, key, &[old_key.to_owned()]).unwrap(),
        payload
    );

    // Tampered payload rejected.
    let mut tampered = signed.clone();
    tampered.payload = tampered.payload.replace("31", "32");
    assert!(verify_multi_merge_receipt(&tampered, key, &[]).is_err());

    // Non-standard axiom rejected even if validly signed!
    let mut bad_ax = sample_payload();
    bad_ax.axioms.push("sorryAx".into());
    let signed_bad = sign_multi_merge_receipt(&bad_ax, key).unwrap();
    assert!(verify_multi_merge_receipt(&signed_bad, key, &[]).is_err());
}
