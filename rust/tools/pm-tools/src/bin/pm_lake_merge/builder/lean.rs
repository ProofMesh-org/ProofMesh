use super::{classify_compile_failure, pipes, AuditLine, DagNodeSpec, AUDIT_MARKER};
use crate::sandbox::{build_lean_command, SandboxConfig};
use pm_domain::are_standard_lean_axioms;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::time::Duration;

pub(super) fn probe_lean_version(
    sandbox: &SandboxConfig,
    lean_bin: &Path,
    lean_path: &str,
    project_dir: &Path,
    build_dir: &Path,
) -> Result<String, String> {
    let mut cmd = build_lean_command(
        sandbox,
        lean_bin,
        &[OsString::from("--version")],
        project_dir,
        build_dir,
        lean_path,
    );
    match pipes::run(&mut cmd, Duration::from_secs(30)) {
        Ok(Some((status, stdout, stderr))) => {
            if !status.success() {
                return Err(format!(
                    "lean --version failed ({status}): {}",
                    stderr.trim()
                ));
            }
            let trimmed = stdout.trim().to_owned();
            if trimmed.is_empty() {
                return Err("lean --version produced empty output".into());
            }
            Ok(trimmed)
        }
        Ok(None) => Err("lean --version timed out after 30s".into()),
        Err(e) => Err(format!("spawn lean --version: {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compile_one_module(
    sandbox: &SandboxConfig,
    lean_bin: &Path,
    lean_path: &str,
    project_dir: &Path,
    build_dir: &Path,
    module: &DagNodeSpec,
    expected_target: &str,
    lean_threads: u16,
    memory_mb: u32,
    timeout_secs: u64,
) -> Result<Option<Vec<String>>, (String, String, String)> {
    let src_path = project_dir.join(&module.rel_path);
    let olean_path = build_dir.join(&module.olean_rel_path);
    if let Some(parent) = olean_path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let lean_args: Vec<OsString> = vec![
        OsString::from("-DautoImplicit=false"),
        OsString::from("-M"),
        OsString::from(memory_mb.to_string()),
        OsString::from("-j"),
        OsString::from(lean_threads.max(1).to_string()),
        OsString::from("-R"),
        project_dir.as_os_str().to_os_string(),
        OsString::from("-o"),
        olean_path.as_os_str().to_os_string(),
        src_path.as_os_str().to_os_string(),
    ];
    let mut cmd = build_lean_command(
        sandbox,
        lean_bin,
        &lean_args,
        project_dir,
        build_dir,
        lean_path,
    );

    let timeout = Duration::from_secs(timeout_secs.max(10));
    let (status, stdout_buf, stderr_buf) = match pipes::run(&mut cmd, timeout) {
        Ok(Some(output)) => output,
        Ok(None) => {
            return Err((
                "infra_fault".to_owned(),
                "timeout".to_owned(),
                format!(
                    "module {} exceeded {}s compile timeout",
                    module.module_name,
                    timeout.as_secs()
                ),
            ));
        }
        Err(e) => {
            return Err((
                "infra_fault".to_owned(),
                "environment".to_owned(),
                format!("failed to run lean for {}: {e}", module.module_name),
            ));
        }
    };

    if !status.success() {
        return Err(classify_compile_failure(
            status,
            &module.module_name,
            &src_path,
            &module.rel_path,
            &stdout_buf,
            &stderr_buf,
        ));
    }

    if !module.is_audit {
        return Ok(None);
    }

    // Strictly parse the kernel audit verdict emitted by Audit.lean.
    let marker_line = stdout_buf
        .lines()
        .find_map(|line| line.trim().strip_prefix(AUDIT_MARKER))
        .ok_or_else(|| {
            (
                "failed".to_owned(),
                "proof_rejected".to_owned(),
                "Audit.lean exited 0 without PM_MULTI_MERGE_AUDIT_OK output".to_owned(),
            )
        })?;
    let parsed: AuditLine = serde_json::from_str(marker_line).map_err(|e| {
        (
            "failed".to_owned(),
            "proof_rejected".to_owned(),
            format!("invalid PM_MULTI_MERGE_AUDIT_OK payload: {e}"),
        )
    })?;
    if parsed.target != expected_target {
        return Err((
            "failed".to_owned(),
            "proof_rejected".to_owned(),
            format!(
                "Audit.lean target {:?} != expected {:?}",
                parsed.target, expected_target
            ),
        ));
    }
    if !are_standard_lean_axioms(&parsed.axioms) {
        return Err((
            "failed".to_owned(),
            "proof_rejected".to_owned(),
            format!(
                "Audit.lean reported non-standard axioms: {:?}",
                parsed.axioms
            ),
        ));
    }
    Ok(Some(parsed.axioms))
}
