//! End-to-end Slice 6 loop regressions: two-round failure-driven expansion and
//! the success-branch ProofMesh task proposal.

use pm_parity_lab::json::Json;
use pm_parity_lab::loop_runner::{run_loop, LoopRequest};

#[test]
fn two_round_loop_is_failure_driven_and_deterministic() {
    let request = LoopRequest::reflection_default();
    let report = run_loop(&request).expect("two-round loop");
    assert_eq!(report.final_status, "failure");
    assert_eq!(report.rounds.len(), 2);
    let first = &report.rounds[0];
    assert!(first.used_separator_y.is_none());
    let constraints = first
        .failure_constraints
        .as_ref()
        .expect("failure constraints");
    assert!(constraints
        .failure_reasons
        .iter()
        .any(|reason| reason == "blocking_barrier_hits"));
    assert!(constraints
        .failure_reasons
        .iter()
        .any(|reason| reason == "analytic_bottleneck"));
    assert!(first.ledger_hits.iter().any(|hit| hit.id == "F-SN-010"));
    let second = &report.rounds[1];
    let expansion = second.expansion.as_ref().expect("round two expansion");
    assert!(!expansion.candidates.is_empty());
    assert!(expansion
        .candidates
        .iter()
        .all(|candidate| candidate.dot_with_separator != 0));
    assert!(second
        .used_separator_y
        .as_ref()
        .is_some_and(|y| y == &constraints.separator_y));
    let again = run_loop(&request).expect("deterministic rerun");
    assert_eq!(report.to_json(), again.to_json());
}

#[test]
fn success_branch_emits_three_digest_isolated_task_proposal() {
    let report = run_loop(&LoopRequest::success_default()).expect("success loop");
    assert_eq!(report.final_status, "success");
    let proposal = report.final_task_proposal.expect("task proposal");
    for field in ["source_sha256", "config_sha256", "report_sha256"] {
        let digest = proposal.get(field).and_then(Json::as_str).unwrap();
        assert_eq!(digest.len(), 64);
        assert!(digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
    }
    assert!(proposal.get("import").is_none());
    assert_eq!(
        proposal
            .get("isolation")
            .and_then(|isolation| isolation.get("research_reference_importable"))
            .and_then(Json::as_bool),
        Some(false)
    );
}
