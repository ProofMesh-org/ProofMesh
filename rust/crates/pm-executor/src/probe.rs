use crate::{run, Limits, Termination};
use pm_domain::ExecutionClass;
use std::{ffi::OsStr, path::Path, sync::atomic::AtomicBool};

/// A trusted local Lean probe. For untrusted submissions the Worker must first
/// implement the existing guards, baseline checks and deployment sandbox policy.
pub struct LeanProbe<'a> {
    pub lean: &'a Path,
    pub directory: &'a Path,
    pub source: &'a str,
    pub declaration: &'a str,
    pub memory_mb: u32,
    pub threads: u16,
}

#[derive(Debug)]
pub enum ProbeOutcome {
    Checked,
    Failed {
        class: ExecutionClass,
        diagnostic: String,
    },
}

pub fn run_trusted_probe(
    probe: &LeanProbe<'_>,
    limits: Limits,
    cancelled: &AtomicBool,
) -> ProbeOutcome {
    execute(probe, limits, cancelled, None)
}

pub(crate) fn execute(
    probe: &LeanProbe<'_>,
    limits: Limits,
    cancelled: &AtomicBool,
    expected_version: Option<&str>,
) -> ProbeOutcome {
    let fail = |class, diagnostic| ProbeOutcome::Failed { class, diagnostic };
    if probe.memory_mb == 0
        || probe.threads == 0
        || !probe.declaration.split('.').all(|s| {
            let mut chars = s.bytes();
            chars.next().is_some_and(|b| b.is_ascii_alphabetic())
                && chars.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return fail(
            ExecutionClass::EnvFault,
            "invalid probe configuration".into(),
        );
    }
    // Bind version evidence to the same compiler invocation as the axiom report.
    let version_command = if expected_version.is_some() {
        "#eval IO.println (\"ProofMeshSelfcheckLean:\" ++ Lean.versionString)\n"
    } else {
        ""
    };
    let source = format!(
        "{}\n{version_command}#print axioms {}\n",
        probe.source, probe.declaration
    );
    let memory = probe.memory_mb.to_string();
    let threads = probe.threads.to_string();
    let args = [
        "-M",
        &memory,
        "-j",
        &threads,
        "-DmaxHeartbeats=400000",
        "-DautoImplicit=false",
        "--stdin",
    ]
    .map(OsStr::new);
    let output = match run(
        probe.lean,
        &args,
        probe.directory,
        source.as_bytes(),
        limits,
        cancelled,
    ) {
        Ok(o) => o,
        Err(e) => return fail(ExecutionClass::EnvFault, e.to_string()),
    };
    let diagnostic = String::from_utf8_lossy(&output.diagnostic).into_owned();
    // A different or unmeasured compiler cannot produce a definitive Lean
    // verdict for a pinned workspace, even if its process exits with code 1.
    let version_matches = expected_version.is_none_or(|expected| {
        let mut measurements = diagnostic
            .lines()
            .filter_map(|line| line.strip_prefix("ProofMeshSelfcheckLean:"));
        measurements.next() == Some(expected) && measurements.next().is_none()
    });
    let wrong_compiler = || {
        fail(
            ExecutionClass::EnvFault,
            "resolved Lean version does not match the pinned verifier baseline".into(),
        )
    };
    match output.termination {
        Termination::Cancelled => fail(ExecutionClass::Transport, "probe cancelled".into()),
        Termination::TimedOut => fail(
            ExecutionClass::ResourceLimit,
            "probe exceeded its time budget".into(),
        ),
        Termination::OutputLimit => fail(
            ExecutionClass::ResourceLimit,
            "probe exceeded its diagnostic budget".into(),
        ),
        Termination::Exited(status) if !status.success() => {
            let source_error = diagnostic
                .lines()
                .any(|s| s.starts_with("<stdin>:") && s.contains(": error:"));
            let class = if status.code() == Some(1) && source_error {
                if !version_matches {
                    return wrong_compiler();
                }
                ExecutionClass::LeanDiag
            } else if diagnostic.contains("out of memory")
                || diagnostic.contains("lean::memory_exception")
            {
                ExecutionClass::ResourceLimit
            } else {
                ExecutionClass::EnvFault
            };
            fail(class, diagnostic)
        }
        Termination::Exited(_) => {
            if !version_matches {
                return wrong_compiler();
            }
            let last = diagnostic.trim_end().lines().last().unwrap_or("");
            let head = format!("'{}'", probe.declaration);
            if diagnostic
                .lines()
                .any(|line| line.contains("declaration uses 'sorry'"))
            {
                return fail(ExecutionClass::LeanDiag, diagnostic);
            }
            if last == format!("{head} does not depend on any axioms") {
                return ProbeOutcome::Checked;
            }
            if let Some(axioms) = last
                .strip_prefix(&format!("{head} depends on axioms: ["))
                .and_then(|s| s.strip_suffix(']'))
            {
                if axioms.split(',').all(|name| {
                    matches!(name.trim(), "propext" | "Classical.choice" | "Quot.sound")
                }) {
                    ProbeOutcome::Checked
                } else {
                    fail(ExecutionClass::LeanDiag, diagnostic)
                }
            } else {
                fail(ExecutionClass::EnvFault, "missing Lean axiom report".into())
            }
        }
    }
}
