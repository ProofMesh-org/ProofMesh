//! Server-owned execution-axis fault attribution aligned with `proofmesh/verifier_contract.py`.

use pm_domain::{ClassifiedOutcome, ExecutionClass, VerifyResultReport};
use regex_automata::meta::Regex;
use std::sync::LazyLock;

static RESOURCE_FAILURE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\boom\b|\bexit(?:ed(?: with)?(?: code| status)?| code| status)?[ :=]+(?:124|137|143)\b",
    )
    .expect("valid resource failure regex")
});

const RESOURCE_MARKERS: &[&str] = &[
    "out of memory",
    "oomkilled",
    "cgroup kill",
    "killed by cgroup",
    "memory limit",
    "resource limit",
    "exceeded its sandbox time budget",
    "timed out after",
    "timeout expired",
    "time limit exceeded",
    "resourcelimit",
];

static OOM_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bexit 137\b|\boom_blowup\b").expect("valid OOM marker regex"));

const OOM_MARKERS: &[&str] = &[
    "cgroup reported",
    "cgroup oom",
    "out of memory",
    "compiler process killed by sandbox oom",
];

const TRANSPORT_MARKERS: &[&str] = &[
    "http 499",
    "http error 499",
    "connection reset",
    "connection refused",
    "connection aborted",
    "broken pipe",
    "transport error",
    "transport failure",
    "remote end closed",
    "remote verifier closed",
    "remote verification timed out",
    "verification lease revoked",
    "no verifier completed job in time",
];

const ENV_FAULT_ALWAYS_MARKERS: &[&str] = &[
    "no space left on device",
    "errno 28",
    "no such image",
    "image not found",
    "cannot connect to the docker daemon",
    "missing verifier executable",
    "launcher exited without observable lean execution",
    "no online verifier supports",
    "no compatible online",
    "configured verifier image is not allowed",
    "remote l2 is disabled",
    "module build failed",
    "missing or malformed lean axiom report",
    "toolkit preflight did not complete",
];

const ENV_FAULT_UNCHECKED_MARKERS: &[&str] = &[
    "verifier dependency missing:",
    "unknown module prefix",
    ".olean",
    "lakefile",
    "lake-manifest.json",
    "manifest unknown",
    "docker: error",
    "permission denied",
    "no such file or directory",
    "failed to launch",
    "compiler process exited with code",
];

fn combined_lowercase_text(report: &VerifyResultReport) -> String {
    let mut parts = Vec::with_capacity(report.errors.len() + 2);
    if !report.diagnostic.is_empty() {
        parts.push(report.diagnostic.as_str());
    }
    if !report.lean_error_digest.is_empty() {
        parts.push(report.lean_error_digest.as_str());
    }
    for err in &report.errors {
        parts.push(err.as_str());
    }
    parts.join("\n").to_ascii_lowercase()
}

/// Detect confirmed compiler/cgroup OOM evidence (never arbitrary timeout prose).
pub fn is_confirmed_oom(report: &VerifyResultReport) -> bool {
    let nested_oom = report
        .resource_limits
        .as_ref()
        .and_then(|limits| limits.get("compile_cgroup_oom_kill"))
        .is_some_and(|evidence| match evidence {
            serde_json::Value::Bool(value) => *value,
            serde_json::Value::Number(value) => value.as_u64().is_some_and(|value| value > 0),
            _ => false,
        });
    if report.compile_cgroup_oom_kill || nested_oom {
        return true;
    }
    let text = combined_lowercase_text(report);
    OOM_PATTERN.is_match(&text) || OOM_MARKERS.iter().any(|m| text.contains(m))
}

/// Classify a worker verification report into the server-owned execution axis.
pub fn classify_verify_result(report: &VerifyResultReport) -> ClassifiedOutcome {
    let effective_ok = report.ok && report.guard_ok && report.errors.is_empty();
    if effective_ok {
        return ClassifiedOutcome {
            effective_ok: true,
            execution_class: None,
            retryable: false,
            counts_toward_job_outcome: true,
            confirmed_oom: false,
            suggested_action: String::new(),
        };
    }

    let text = combined_lowercase_text(report);
    let confirmed_oom = is_confirmed_oom(report);
    let reported_class = report
        .execution_class
        .as_deref()
        .and_then(ExecutionClass::parse);

    if !report.guard_ok {
        return ClassifiedOutcome {
            effective_ok: false,
            execution_class: Some(ExecutionClass::LeanDiag),
            retryable: false,
            counts_toward_job_outcome: true,
            confirmed_oom: false,
            suggested_action: "Revise the Lean proof using the attached compiler diagnostic."
                .into(),
        };
    }

    let resource_failure = confirmed_oom
        || RESOURCE_FAILURE_PATTERN.is_match(&text)
        || RESOURCE_MARKERS.iter().any(|m| text.contains(m))
        || (!report.compiler_checked && reported_class == Some(ExecutionClass::ResourceLimit));
    if resource_failure {
        return ClassifiedOutcome {
            effective_ok: false,
            execution_class: Some(ExecutionClass::ResourceLimit),
            retryable: true,
            counts_toward_job_outcome: false,
            confirmed_oom,
            suggested_action: "Retry on a larger verifier tier, or split and simplify the proof."
                .into(),
        };
    }

    let transport_failure = (!report.compiler_checked
        && reported_class == Some(ExecutionClass::Transport))
        || TRANSPORT_MARKERS.iter().any(|m| text.contains(m));
    if transport_failure {
        return ClassifiedOutcome {
            effective_ok: false,
            execution_class: Some(ExecutionClass::Transport),
            retryable: true,
            counts_toward_job_outcome: false,
            confirmed_oom: false,
            suggested_action: "Retry the same request after a short backoff.".into(),
        };
    }

    let env_failure = ENV_FAULT_ALWAYS_MARKERS.iter().any(|m| text.contains(m))
        || (!report.compiler_checked
            && (reported_class == Some(ExecutionClass::EnvFault)
                || ENV_FAULT_UNCHECKED_MARKERS.iter().any(|m| text.contains(m))));
    if env_failure {
        return ClassifiedOutcome {
            effective_ok: false,
            execution_class: Some(ExecutionClass::EnvFault),
            retryable: true,
            counts_toward_job_outcome: false,
            confirmed_oom: false,
            suggested_action:
                "Retry on another verifier worker; this attempt is an environment fault.".into(),
        };
    }

    if report.compiler_checked || report.backend == "mock" {
        return ClassifiedOutcome {
            effective_ok: false,
            execution_class: Some(ExecutionClass::LeanDiag),
            retryable: false,
            counts_toward_job_outcome: true,
            confirmed_oom: false,
            suggested_action: "Revise the Lean proof using the attached compiler diagnostic."
                .into(),
        };
    }

    // Unchecked failure without compiler evidence is treated conservatively as ENV_FAULT.
    ClassifiedOutcome {
        effective_ok: false,
        execution_class: Some(ExecutionClass::EnvFault),
        retryable: true,
        counts_toward_job_outcome: false,
        confirmed_oom: false,
        suggested_action: "Retry on another verifier worker; this attempt is an environment fault."
            .into(),
    }
}
