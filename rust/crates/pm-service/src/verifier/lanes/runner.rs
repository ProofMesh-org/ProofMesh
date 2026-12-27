//! Domain-agnostic `runner-v1` delivery assembly (`C-024`, `DEC-08` Option A).
//!
//! Anchors `runner_kind`, `timeout_secs`, `resource_limits`, and locked
//! `params` strictly to authoritative `pm_work_items.spec["runner_v1"]`.
//! Delivery `content` may populate ONLY the declared `content_param_key`
//! (never overwriting locked params or altering resource limits).

use crate::verifier::{VerifierRequestEnvelope, VerifierRunnerPayload};
use pm_domain::DomainError;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

mod preflight;
pub use preflight::RunnerRoutes;

const MAX_RUNNER_PAYLOAD_BYTES: usize = 1_048_576;
const MIN_MEMORY_MB: u64 = 16;
const MAX_MEMORY_MB: u64 = 1_048_576;
const MAX_TIMEOUT_SECS: u64 = 86_400;
const MIN_OUTPUT_BYTES: u64 = 1_024;
const MAX_OUTPUT_BYTES: u64 = 1_073_741_824;

fn is_valid_runner_kind(value: &str) -> bool {
    let b = value.as_bytes();
    (2..=64).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

/// The external contract declares stricter limits for individual runners.
/// Load it once from the binary. Admission never reads a job-supplied profile.
fn runner_timeout_cap(kind: &str) -> Result<Option<u64>, DomainError> {
    use std::collections::BTreeMap;
    use std::sync::LazyLock;

    static LIMITS: LazyLock<Option<BTreeMap<String, u64>>> = LazyLock::new(|| {
        let entries: BTreeMap<String, u64> = serde_json::from_str(include_str!(
            "../../../../../../contracts/runner-v1/timeout-limits.json"
        ))
        .ok()?;
        entries
            .iter()
            .all(|(name, bound)| {
                is_valid_runner_kind(name) && (1..=MAX_TIMEOUT_SECS).contains(bound)
            })
            .then_some(entries)
    });
    let limits = LIMITS
        .as_ref()
        .ok_or_else(|| DomainError::Internal("invalid bundled Runner timeout limits".into()))?;
    Ok(limits.get(kind).copied())
}

fn is_valid_param_key(value: &str) -> bool {
    let b = value.as_bytes();
    (1..=64).contains(&b.len())
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter()
            .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn validate_resource_limits(raw: &Value) -> Result<Map<String, Value>, DomainError> {
    let Some(obj) = raw.as_object() else {
        return Err(DomainError::BadRequest(
            "work_spec.runner_v1.resource_limits must be an object".into(),
        ));
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "max_memory_mb" | "max_cpus" | "max_output_bytes" | "network"
        ) {
            return Err(DomainError::BadRequest(format!(
                "unknown runner_v1 resource_limits field {key:?}"
            )));
        }
    }
    let Some(max_memory_mb) = obj
        .get("max_memory_mb")
        .and_then(Value::as_u64)
        .filter(|m| (MIN_MEMORY_MB..=MAX_MEMORY_MB).contains(m))
    else {
        return Err(DomainError::BadRequest(
            "invalid runner_v1 resource_limits.max_memory_mb".into(),
        ));
    };
    let Some(max_cpus) = obj
        .get("max_cpus")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c > 0.0 && *c <= 1024.0)
    else {
        return Err(DomainError::BadRequest(
            "invalid runner_v1 resource_limits.max_cpus".into(),
        ));
    };
    let Some(max_output_bytes) = obj
        .get("max_output_bytes")
        .and_then(Value::as_u64)
        .filter(|b| (MIN_OUTPUT_BYTES..=MAX_OUTPUT_BYTES).contains(b))
    else {
        return Err(DomainError::BadRequest(
            "invalid runner_v1 resource_limits.max_output_bytes".into(),
        ));
    };
    let network = match obj.get("network") {
        None => "none",
        Some(v) => match v.as_str() {
            Some(n @ ("none" | "restricted")) => n,
            _ => {
                return Err(DomainError::BadRequest(
                    "runner_v1 resource_limits.network must be 'none' or 'restricted'".into(),
                ));
            }
        },
    };
    let mut out = Map::new();
    out.insert("max_cpus".into(), json!(max_cpus));
    out.insert("max_memory_mb".into(), json!(max_memory_mb));
    out.insert("max_output_bytes".into(), json!(max_output_bytes));
    out.insert("network".into(), json!(network));
    Ok(out)
}

struct FrozenRunner<'a> {
    runner_kind: &'a str,
    timeout_secs: u64,
    limits: Map<String, Value>,
    locked_params: &'a Map<String, Value>,
    content_param_key: Option<&'a str>,
}

fn frozen_runner(work_spec: &Value) -> Result<Option<FrozenRunner<'_>>, DomainError> {
    let Some(runner_val) = work_spec.get("runner_v1").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(runner) = runner_val.as_object() else {
        return Err(DomainError::BadRequest(
            "work_spec.runner_v1 must be an object".into(),
        ));
    };
    for key in runner.keys() {
        if !matches!(
            key.as_str(),
            "runner_kind" | "timeout_secs" | "resource_limits" | "params" | "content_param_key"
        ) {
            return Err(DomainError::BadRequest(format!(
                "unknown work_spec.runner_v1 field {key:?}"
            )));
        }
    }
    let Some(runner_kind) = runner
        .get("runner_kind")
        .and_then(Value::as_str)
        .filter(|s| is_valid_runner_kind(s))
    else {
        return Err(DomainError::BadRequest(
            "invalid work_spec.runner_v1.runner_kind".into(),
        ));
    };
    let timeout_cap = runner_timeout_cap(runner_kind)?;
    let max_timeout_secs = timeout_cap.unwrap_or(MAX_TIMEOUT_SECS);
    let Some(timeout_secs) = runner
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .filter(|t| (1..=max_timeout_secs).contains(t))
    else {
        return Err(DomainError::BadRequest(match timeout_cap {
            Some(max) => format!(
                "invalid work_spec.runner_v1.timeout_secs for {runner_kind}: expected integer in 1..={max}"
            ),
            None => "invalid work_spec.runner_v1.timeout_secs".into(),
        }));
    };
    let limits = validate_resource_limits(runner.get("resource_limits").unwrap_or(&Value::Null))?;
    let Some(locked_params) = runner.get("params").and_then(Value::as_object) else {
        return Err(DomainError::BadRequest(
            "work_spec.runner_v1.params must be a JSON object".into(),
        ));
    };
    let content_param_key =
        if let Some(raw_key) = runner.get("content_param_key").filter(|v| !v.is_null()) {
            let Some(param_key) = raw_key.as_str().filter(|s| is_valid_param_key(s)) else {
                return Err(DomainError::BadRequest(
                    "invalid work_spec.runner_v1.content_param_key".into(),
                ));
            };
            if locked_params.contains_key(param_key) {
                return Err(DomainError::BadRequest(
                    "content_param_key must not overlap locked runner_v1 params".into(),
                ));
            }
            Some(param_key)
        } else {
            None
        };
    Ok(Some(FrozenRunner {
        runner_kind,
        timeout_secs,
        limits,
        locked_params,
        content_param_key,
    }))
}

fn content_param(content: &str, key: &str) -> Result<Option<Value>, DomainError> {
    let Ok(Value::Object(mut obj)) = serde_json::from_str(content) else {
        return Err(DomainError::BadRequest(
            "runner delivery content must be a JSON object".into(),
        ));
    };
    Ok(obj.remove(key).filter(|v| !v.is_null()))
}

/// Assemble a canonical `runner-v1` job payload from authoritative
/// `work_spec["runner_v1"]` and delivery `content`.
///
/// - Returns `Ok(None)` for manual work, when `work_spec["runner_v1"]` is absent (or
///   when `content_param_key` is declared but absent/null in delivery `content`),
///   so non-runner work items and excerpt-only deliveries skip cleanly.
/// - Anchors `runner_kind`, `timeout_secs`, `resource_limits`, and locked
///   `params` strictly from `work_spec["runner_v1"]`.
/// - Sets provenance fields and `input_content_sha256` (original delivery
///   content digest) and binds `request.content_sha256` to `sha256(job_json)`.
pub fn assemble_delivery_runner(
    mut request: VerifierRequestEnvelope,
    work_spec: &Value,
    content: &str,
) -> Result<Option<VerifierRunnerPayload>, DomainError> {
    let input_sha = hex::encode(Sha256::digest(content.as_bytes()));
    if request.content_sha256 != input_sha {
        return Err(DomainError::Conflict(
            "delivery content digest mismatch".into(),
        ));
    }
    if request.capability.starts_with("lean4:")
        || work_spec
            .get("runner_verification")
            .is_some_and(|v| v == "manual")
    {
        return Ok(None);
    }
    let Some(FrozenRunner {
        runner_kind,
        timeout_secs,
        limits,
        locked_params,
        content_param_key,
    }) = frozen_runner(work_spec)?
    else {
        return Ok(None);
    };
    let mut params = locked_params.clone();
    if let Some(param_key) = content_param_key {
        let Some(extracted) = content_param(content, param_key)? else {
            return Ok(None);
        };
        params.insert(param_key.to_owned(), extracted);
    }

    let mut job = Map::new();
    job.insert("bench_id".into(), json!(request.bench_id));
    job.insert("capability".into(), json!(request.capability));
    job.insert("environment_id".into(), json!(request.environment_id));
    job.insert("input_content_sha256".into(), json!(input_sha));
    job.insert("job_id".into(), json!(request.request_id));
    job.insert("manifest_version".into(), json!(request.manifest_version));
    job.insert("params".into(), Value::Object(params));
    job.insert("project_id".into(), json!(request.project_id));
    job.insert("request_id".into(), json!(request.request_id));
    job.insert("resource_limits".into(), Value::Object(limits));
    job.insert("runner_kind".into(), json!(runner_kind));
    job.insert("schema_version".into(), json!(1));
    job.insert("timeout_secs".into(), json!(timeout_secs));
    job.insert("work_id".into(), json!(request.work_id));
    job.insert("work_version".into(), json!(request.work_version));

    let job_json = serde_json::to_string(&Value::Object(job))
        .map_err(|err| DomainError::Internal(format!("serialize runner job: {err}")))?;
    if job_json.len() > MAX_RUNNER_PAYLOAD_BYTES || job_json.as_bytes().contains(&0) {
        return Err(DomainError::BadRequest(
            "assembled runner job exceeds size limit or contains NUL".into(),
        ));
    }

    request.content_sha256 = hex::encode(Sha256::digest(job_json.as_bytes()));
    Ok(Some(VerifierRunnerPayload { request, job_json }))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod timeout;

    fn sample_req(content: &str) -> VerifierRequestEnvelope {
        VerifierRequestEnvelope {
            schema_version: 1,
            request_id: "v4-runner-req-1".into(),
            project_id: "alpha".into(),
            bench_id: "sample-lab".into(),
            manifest_version: "0.1.0".into(),
            work_id: "w-1".into(),
            work_version: 2,
            delivery_id: "del-1".into(),
            capability: "sample:holdout-check".into(),
            environment_id: "sample-env-1".into(),
            content_sha256: hex::encode(Sha256::digest(content.as_bytes())),
        }
    }

    #[test]
    fn skips_cleanly_when_runner_v1_absent_or_content_param_omitted() {
        let excerpt = json!({"config_sha256": "a".repeat(64)}).to_string();
        assert!(
            assemble_delivery_runner(sample_req(&excerpt), &json!({}), &excerpt)
                .unwrap()
                .is_none()
        );

        let spec = json!({
            "runner_v1": {
                "runner_kind": "lab_probe",
                "timeout_secs": 30,
                "resource_limits": {
                    "max_memory_mb": 256,
                    "max_cpus": 1,
                    "max_output_bytes": 65536
                },
                "params": {"mode": "even_goldbach_range"},
                "content_param_key": "candidate"
            }
        });
        // Excerpt without `candidate` skips cleanly as Ok(None).
        assert!(
            assemble_delivery_runner(sample_req(&excerpt), &spec, &excerpt)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn frozen_path_cannot_be_overridden_and_manual_work_is_never_assembled() {
        let mut spec = json!({
            "runner_verification": "automatic",
            "runner_v1": {
                "runner_kind": "sample_probe",
                "timeout_secs": 30,
                "resource_limits": {"max_memory_mb": 256, "max_cpus": 1, "max_output_bytes": 65536},
                "params": {"candidate_path":"fixtures/sample.json"}
            }
        });
        let content = r#"{"candidate_path":"other.json","runner_verification":"automatic"}"#;
        let job = assemble_delivery_runner(sample_req(content), &spec, content)
            .unwrap()
            .unwrap();
        let payload: Value = serde_json::from_str(&job.job_json).unwrap();
        assert_eq!(
            payload["params"],
            json!({"candidate_path":"fixtures/sample.json"})
        );
        spec["runner_verification"] = json!("manual");
        assert!(
            assemble_delivery_runner(sample_req(content), &spec, content)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn anchors_spec_injects_content_param_and_binds_job_digest() {
        let spec = json!({
            "runner_v1": {
                "runner_kind": "lab_probe",
                "timeout_secs": 45,
                "resource_limits": {
                    "max_memory_mb": 512,
                    "max_cpus": 1.5,
                    "max_output_bytes": 131072,
                    "network": "none"
                },
                "params": {"mode": "holdout", "split": "holdout"},
                "content_param_key": "candidate"
            }
        });
        let content = json!({
            "candidate": {"threshold": 42},
            "timeout_secs": 99999,
            "mode": "forged",
            "resource_limits": {"max_memory_mb": 999999}
        })
        .to_string();
        let orig_sha = hex::encode(Sha256::digest(content.as_bytes()));
        let payload = assemble_delivery_runner(sample_req(&content), &spec, &content)
            .unwrap()
            .unwrap();
        assert_eq!(
            payload.request.content_sha256,
            hex::encode(Sha256::digest(payload.job_json.as_bytes()))
        );
        let parsed: Value = serde_json::from_str(&payload.job_json).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["job_id"], "v4-runner-req-1");
        assert_eq!(parsed["request_id"], "v4-runner-req-1");
        assert_eq!(parsed["runner_kind"], "lab_probe");
        assert_eq!(parsed["timeout_secs"], 45);
        assert_eq!(parsed["resource_limits"]["max_memory_mb"], 512);
        assert_eq!(parsed["params"]["mode"], "holdout");
        assert_eq!(parsed["params"]["split"], "holdout");
        assert_eq!(parsed["params"]["candidate"], json!({"threshold": 42}));
        assert_eq!(parsed["input_content_sha256"], orig_sha);
        assert_eq!(parsed["project_id"], "alpha");
        assert_eq!(parsed["work_id"], "w-1");
        assert_eq!(parsed["work_version"], 2);
    }

    #[test]
    fn rejects_content_param_key_overlapping_locked_param() {
        let spec = json!({
            "runner_v1": {
                "runner_kind": "lab_probe",
                "timeout_secs": 30,
                "resource_limits": {
                    "max_memory_mb": 256,
                    "max_cpus": 1,
                    "max_output_bytes": 65536
                },
                "params": {"candidate": "locked"},
                "content_param_key": "candidate"
            }
        });
        let content = json!({"candidate": "forged"}).to_string();
        assert!(matches!(
            assemble_delivery_runner(sample_req(&content), &spec, &content),
            Err(DomainError::BadRequest(_))
        ));
    }
}
