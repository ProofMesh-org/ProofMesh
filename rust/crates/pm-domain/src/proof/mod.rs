//! Phase 3 proof-graph node lease, optimistic CAS, idempotent receipt, and
//! collaboration domain models (pure, I/O-free).

mod collaboration;
mod leases;
mod overview;
mod submissions;
mod verification;

pub use collaboration::*;
pub use leases::*;
pub use overview::*;
pub use submissions::*;
pub use verification::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DomainError;
    use serde_json::json;

    #[test]
    fn plain_failure_receipts_keep_the_legacy_json_shape() {
        let legacy = json!({
            "failure_id": 1, "node_id": "n", "version": 2, "lease_epoch": 3,
            "status": "OPEN", "released": true, "replayed": false
        });
        let receipt: ReportFailureOutcome = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(receipt.counterexample_disposition, None);
        assert_eq!(json!(receipt), legacy);
    }

    #[test]
    fn count_evidence_checks_credentials_after_cleaning_peer_text() {
        let input = CountCounterexampleInput {
            instance: "N=2".into(),
            reproduction: format!("pm\u{200b}i_{}", "x".repeat(24)),
            lhs_lower_bound: 2,
            rhs_upper_bound: 1,
        };
        assert!(matches!(
            input.normalize("STATEMENT_FALSE", Some(1)),
            Err(DomainError::BadRequest(message)) if message.contains("credential")
        ));
    }

    #[test]
    fn child_node_spec_deserializes_with_legacy_defaults() {
        let spec: ChildNodeSpec = serde_json::from_str(r#"{"node_id":"c_1","statement":"True"}"#)
            .expect("minimal ChildNodeSpec should deserialize");
        assert_eq!(spec.node_id, "c_1");
        assert_eq!(spec.statement, "True");
        assert_eq!(spec.hole_name, None);
        assert!(spec.imports.is_empty());
        assert!(spec.depends_on.is_empty());
        assert_eq!(spec.difficulty, "normal");
        assert_eq!(spec.min_tier, None);
        assert_eq!(spec.preferred_tier, None);
        assert!(spec.hypothesis_changes.is_empty());
        assert_eq!(spec.planner_guidance, "");
    }
}
