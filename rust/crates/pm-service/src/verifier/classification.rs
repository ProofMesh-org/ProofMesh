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
    "failed to create thread",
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

fn has_cgroup_oom(report: &VerifyResultReport) -> bool {
    let nested_oom = report
        .resource_limits
        .as_ref()
        .and_then(|limits| limits.get("compile_cgroup_oom_kill"))
        .is_some_and(|evidence| match evidence {
            serde_json::Value::Bool(value) => *value,
            serde_json::Value::Number(value) => value.as_u64().is_some_and(|value| value > 0),
            _ => false,
        });
    report.compile_cgroup_oom_kill || nested_oom
}

static SOURCE_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^.*\.lean:[0-9]+:[0-9]+: error:").expect("valid Lean error location")
});

fn checked_diagnostic(report: &VerifyResultReport, text: &str) -> bool {
    // Lean can echo arbitrary proof text in any of the three diagnostic fields.
    // Legacy workers may omit the class but still provide a source location.
    report.compiler_checked
        && (report.execution_class.as_deref() == Some("LEAN_DIAG") || SOURCE_ERROR.is_match(text))
}

fn oom_marker(text: &str) -> bool {
    OOM_PATTERN.is_match(text) || OOM_MARKERS.iter().any(|m| text.contains(m))
}

/// Detect confirmed compiler/cgroup OOM evidence (never arbitrary timeout prose).
pub fn is_confirmed_oom(report: &VerifyResultReport) -> bool {
    let text = combined_lowercase_text(report);
    has_cgroup_oom(report) || (!checked_diagnostic(report, &text) && oom_marker(&text))
}

fn lean_diagnostic() -> ClassifiedOutcome {
    ClassifiedOutcome {
        effective_ok: false,
        execution_class: Some(ExecutionClass::LeanDiag),
        retryable: false,
        counts_toward_job_outcome: true,
        confirmed_oom: false,
        suggested_action: "Revise the Lean proof using the attached compiler diagnostic.".into(),
    }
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
    let cgroup_oom = has_cgroup_oom(report);
    let reported_class = report
        .execution_class
        .as_deref()
        .and_then(ExecutionClass::parse);

    if !report.guard_ok || (!cgroup_oom && checked_diagnostic(report, &text)) {
        return lean_diagnostic();
    }

    let confirmed_oom = cgroup_oom || oom_marker(&text);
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

    // Unlocated checked diagnostics can also quote transport and host errors.
    // An absent axiom report is generated by the verifier after compilation.
    if report.compiler_checked
        && report.diagnostic.trim() != "missing or malformed Lean axiom report"
    {
        return lean_diagnostic();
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
        return lean_diagnostic();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_source_text_cannot_trigger_cooldown_retry_or_escalation() {
        for marker in [
            "no space left on device",
            "connection reset",
            "out of memory",
            "exit 137",
            "timed out after",
            "failed to create thread",
        ] {
            let report = VerifyResultReport {
                guard_ok: true,
                compiler_checked: true,
                diagnostic: format!("Proof.lean:4:2: error: {marker}"),
                errors: vec![marker.into()],
                lean_error_digest: marker.into(),
                ..Default::default()
            };
            let outcome = classify_verify_result(&report);
            assert_eq!(
                outcome.execution_class,
                Some(ExecutionClass::LeanDiag),
                "{marker}"
            );
            assert!(outcome.counts_toward_job_outcome);
            assert!(!outcome.retryable && !is_confirmed_oom(&report));
        }
    }

    #[test]
    fn structured_oom_still_overrides_source_text_and_unchecked_faults_retry() {
        let mut report = VerifyResultReport {
            guard_ok: true,
            diagnostic: "no space left on device".into(),
            ..Default::default()
        };
        let outcome = classify_verify_result(&report);
        assert_eq!(outcome.execution_class, Some(ExecutionClass::EnvFault));
        assert!(outcome.retryable);

        report.compiler_checked = true;
        assert_eq!(
            classify_verify_result(&report).execution_class,
            Some(ExecutionClass::LeanDiag)
        );
        report.diagnostic = "Proof.lean:4:2: error: no space left on device".into();
        report.resource_limits = Some(serde_json::Map::from_iter([(
            "compile_cgroup_oom_kill".into(),
            1.into(),
        )]));
        let outcome = classify_verify_result(&report);
        assert_eq!(outcome.execution_class, Some(ExecutionClass::ResourceLimit));
        assert!(outcome.retryable && outcome.confirmed_oom);
    }

    #[test]
    fn thread_exhaustion_classifies_as_non_oom_resource_limit() {
        let diag = "libc++abi: terminating due to uncaught exception of type lean::exception: \
                    failed to create thread: Resource temporarily unavailable\n";
        let report = VerifyResultReport {
            ok: false,
            guard_ok: true,
            compiler_checked: false,
            backend: "lean".into(),
            diagnostic: diag.into(),
            errors: vec![diag.into()],
            lean_error_digest: diag.trim().into(),
            ..Default::default()
        };
        let outcome = classify_verify_result(&report);
        assert_eq!(outcome.execution_class, Some(ExecutionClass::ResourceLimit));
        assert!(outcome.retryable);
        assert!(!outcome.counts_toward_job_outcome);
        assert!(!outcome.confirmed_oom);
        assert!(!is_confirmed_oom(&report));
    }
}
