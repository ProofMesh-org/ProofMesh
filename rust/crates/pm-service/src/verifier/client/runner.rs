//! Data-only `runner-v1` payload and enqueue helper for `HttpExternalVerifier` (`C-024`).

use super::{HttpExternalVerifier, VerifierRequestEnvelope};
use pm_domain::DomainError;
use serde::{Deserialize, Serialize};

/// Data-only `runner-v1` verification payload sent to `POST /v1/enqueue-runner`.
/// Only verbatim canonical `job_json` and the 11-field request envelope cross
/// the network; executable paths stay operator-pinned on `pm-worker`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierRunnerPayload {
    pub request: VerifierRequestEnvelope,
    pub job_json: String,
}

pub(super) async fn enqueue_trusted_runner(
    client: &HttpExternalVerifier,
    payload: &VerifierRunnerPayload,
) -> Result<String, DomainError> {
    let body = serde_json::to_value(payload)
        .map_err(|err| DomainError::Internal(format!("serialize runner payload: {err}")))?;
    client
        .post_enqueue("enqueue-runner", &payload.request, &body)
        .await
}

#[cfg(test)]
mod tests {
    use super::super::{
        tests::{sample_request, sign_view, spawn_scripted_http_server},
        verify_signed_status, ExternalVerifierApi, ExternalVerifierConfig, HttpExternalVerifier,
        TrustedJobStatus, TrustedVerifierConfig,
    };
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::collections::BTreeSet;
    use std::time::Duration;

    #[tokio::test]
    async fn enqueue_trusted_runner_posts_to_enqueue_runner_and_accepts_invalid_input_receipt() {
        let mut req = sample_request();
        req.capability = "sample:holdout-check".into();
        req.bench_id = "sample-lab".into();
        req.environment_id = "sample-env-1".into();
        let job_json = json!({
            "schema_version": 1,
            "job_id": req.request_id,
            "request_id": req.request_id,
            "runner_kind": "lab_probe",
            "params": {"mode": "even_goldbach_range"},
            "timeout_secs": 30,
            "resource_limits": {
                "max_memory_mb": 256,
                "max_cpus": 1,
                "max_output_bytes": 65536,
                "network": "none"
            }
        })
        .to_string();
        req.content_sha256 = hex::encode(Sha256::digest(job_json.as_bytes()));

        let key = "receipt-secret-0123456789abcdef01234";
        let mut receipt = serde_json::to_value(&req).unwrap();
        receipt.as_object_mut().unwrap().extend(
            json!({
                "lease_id": "lease-0000000000000001",
                "worker_id": "runner-1",
                "epoch": 1,
                "attempt": 1,
                "outcome": "infra_fault",
                "failure_class": "invalid_input",
                "trusted": false
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let view = sign_view(&req, &receipt, key);
        assert!(matches!(
            verify_signed_status(&view, &req, &[key], "runner-1").unwrap(),
            TrustedJobStatus::Completed {
                outcome,
                trusted: false,
                failure_class: Some(fc),
                verified: false,
                ..
            } if outcome == "infra_fault" && fc == "invalid_input"
        ));

        let (url, recorded, handle) = spawn_scripted_http_server(vec![(
            200,
            json!({"status": "enqueued", "request_id": req.request_id}).to_string(),
        )]);
        let client = HttpExternalVerifier::new(ExternalVerifierConfig {
            trusted: Some(TrustedVerifierConfig {
                url,
                submit_token: "submit-secret-0123456789abcdef012345".into(),
                receipt_key: key.into(),
                fallback_receipt_keys: vec![],
                pmev_receipt_keys: vec![],
                worker_id: "runner-1".into(),
                capability: "sample:holdout-check".into(),
                environment_id: "sample-env-1".into(),
                required_modules: BTreeSet::new(),
                same_host_plans: None,
            }),
            reconcile_interval: Duration::from_secs(1),
        })
        .unwrap();
        let payload = VerifierRunnerPayload {
            request: req.clone(),
            job_json: job_json.clone(),
        };
        assert_eq!(
            client.enqueue_trusted_runner(&payload).await.unwrap(),
            "enqueued"
        );
        handle.join().unwrap();

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/v1/enqueue-runner");
        let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
        assert_eq!(body["job_json"], job_json);
        assert_eq!(body["request"]["request_id"], req.request_id);
    }
}
