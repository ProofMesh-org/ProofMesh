use super::extract_diagnostic_snippet;
use std::path::Path;

const MAX_DIAGNOSTIC_SNIPPET_CHARS: usize = 1600;

/// Fail-safe classification of a non-zero Lean / sandbox exit status.
///
/// Mirrors `ProofMesh-Verifier` (`pm-executor/src/probe.rs`): ONLY exits with
/// positive Lean source-error diagnostics (`<file>:<line>:<col>: error`) and
/// zero sandbox/loader/environment failure signatures may return
/// `("failed", "proof_rejected")`. Any `bwrap:` failure, missing executable,
/// broken `LEAN_PATH` / `.olean`, dynamic loader error, signal kill, OOM, or
/// unclassified non-zero exit fails safe as `infra_fault` so deployment issues
/// NEVER terminate valid tasks into `MERGE_FAILED`.
pub fn classify_compile_failure(
    status: std::process::ExitStatus,
    module_name: &str,
    src_path: &Path,
    rel_path: &str,
    stdout_buf: &str,
    stderr_buf: &str,
) -> (String, String, String) {
    let combined = format!("{stderr_buf}\n{stdout_buf}");
    let low = combined.to_lowercase();
    let snippet = extract_diagnostic_snippet(stdout_buf, stderr_buf, MAX_DIAGNOSTIC_SNIPPET_CHARS);

    // 1. Signal kill / OOM / memory abort -> infra_fault/resource_limit.
    if status.code().is_none()
        || matches!(status.code(), Some(137))
        || (matches!(status.code(), Some(134))
            && (low.contains("memory_exception") || low.contains("std::bad_alloc")))
        || low.contains("out of memory")
        || low.contains("std::bad_alloc")
        || low.contains("excessive memory consumption")
        || low.contains("resource temporarily unavailable")
    {
        return (
            "infra_fault".to_owned(),
            "resource_limit".to_owned(),
            format!("module {module_name} hit resource limit ({status}): {snippet}"),
        );
    }

    // 2. Sandbox / launcher / dynamic loader / LEAN_PATH environment failure -> infra_fault/environment.
    let is_env_failure = matches!(status.code(), Some(126 | 127))
        || stderr_buf
            .lines()
            .any(|line| line.trim_start().starts_with("bwrap:"))
        || low.contains("error while loading shared libraries")
        || low.contains("cannot open shared object file")
        || low.contains("unknown module prefix")
        || low.contains("not found in the lean_path")
        || low.contains("incompatible header")
        || (low.contains("object file '") && low.contains("does not exist"));
    if is_env_failure {
        return (
            "infra_fault".to_owned(),
            "environment".to_owned(),
            format!("module {module_name} hit sandbox/environment failure ({status}): {snippet}"),
        );
    }

    // 3. Require explicit Lean 4 source/kernel error diagnostic on this module
    //    before emitting terminal `failed/proof_rejected`.
    if has_lean_source_error(src_path, rel_path, stdout_buf, stderr_buf) {
        return (
            "failed".to_owned(),
            "proof_rejected".to_owned(),
            format!("module {module_name} failed ({status}): {snippet}"),
        );
    }

    // 4. Unclassified non-zero exit (e.g. sandbox wrapper error without `bwrap:`
    //    prefix) fails safe to `infra_fault/environment`.
    (
        "infra_fault".to_owned(),
        "environment".to_owned(),
        format!(
            "module {module_name} exited non-zero without Lean source diagnostic ({status}): {snippet}"
        ),
    )
}

/// Checks whether Lean emitted a structured `<file>:<line>:<col>: error`
/// diagnostic referencing `src_path` / `rel_path` (matching
/// `pm-executor/src/probe.rs::has_source_error`).
fn has_lean_source_error(
    src_path: &Path,
    rel_path: &str,
    stdout_buf: &str,
    stderr_buf: &str,
) -> bool {
    let src_str = src_path.to_string_lossy();
    let file_name = src_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    stdout_buf.lines().chain(stderr_buf.lines()).any(|line| {
        let trimmed = line.trim_start();
        let rest = if let Some(r) = trimmed.strip_prefix(src_str.as_ref()) {
            r
        } else if let Some(r) = trimmed.strip_prefix(rel_path) {
            r
        } else if let Some(ref fname) = file_name {
            if let Some(pos) = trimmed.find(fname.as_str()) {
                &trimmed[pos + fname.len()..]
            } else {
                return false;
            }
        } else {
            return false;
        };
        let Some(after_colon) = rest.strip_prefix(':') else {
            return false;
        };
        let mut fields = after_colon.splitn(3, ':');
        let line_no = fields.next().unwrap_or("");
        let col_no = fields.next().unwrap_or("");
        let message = fields.next().unwrap_or("");
        [line_no, col_no]
            .iter()
            .all(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
            && message.strip_prefix(" error").is_some_and(|tail| {
                tail.is_empty()
                    || matches!(
                        tail.as_bytes().first(),
                        Some(b':') | Some(b'(') | Some(b' ')
                    )
            })
    })
}
