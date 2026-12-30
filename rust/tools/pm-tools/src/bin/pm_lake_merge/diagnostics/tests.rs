use super::classify_compile_failure;
use std::path::Path;

#[cfg(unix)]
fn exit_status(code: i32) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(code << 8)
}

#[cfg(windows)]
fn exit_status(code: u32) -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(code)
}

#[test]
fn classify_failure_fails_safe_on_sandbox_or_env_errors_and_detects_real_lean_errors() {
    let src = Path::new("/tmp/proj/ProofMeshTask/Node_n1.lean");
    let rel = "ProofMeshTask/Node_n1.lean";

    // 1. bwrap mount/exec error -> infra_fault/environment (NEVER proof_rejected).
    let (out, fc, _) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Node_n1",
        src,
        rel,
        "",
        "bwrap: Can't bind /tmp/work/build: Permission denied\n",
    );
    assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));

    // 2. Exit 127 / 126 -> infra_fault/environment.
    for code in [126, 127] {
        let (out, fc, _) = classify_compile_failure(
            exit_status(code),
            "ProofMeshTask.Node_n1",
            src,
            rel,
            "",
            "exec failed",
        );
        assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));
    }

    // 3. Empty/unclassified non-zero exit -> infra_fault/environment.
    let (out, fc, _) =
        classify_compile_failure(exit_status(1), "ProofMeshTask.Node_n1", src, rel, "", "");
    assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));

    // 4. Missing Mathlib / broken LEAN_PATH -> infra_fault/environment.
    let (out, fc, _) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Node_n1",
        src,
        rel,
        "/tmp/proj/ProofMeshTask/Node_n1.lean:1:0: error: unknown module prefix 'Mathlib'\n",
        "",
    );
    assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));

    // 5. Genuine Lean 4 proof error -> failed/proof_rejected.
    let (out, fc, _) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Node_n1",
        src,
        rel,
        "/tmp/proj/ProofMeshTask/Node_n1.lean:12:4: error: type mismatch\n",
        "",
    );
    assert_eq!((out.as_str(), fc.as_str()), ("failed", "proof_rejected"));

    // 6. Lean 4.36 error(tag) format -> failed/proof_rejected.
    let (out, fc, _) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Node_n1",
        src,
        rel,
        "/tmp/proj/ProofMeshTask/Node_n1.lean:12:4: error(lean.unknownIdentifier): unknown identifier 'x'\n",
        "",
    );
    assert_eq!((out.as_str(), fc.as_str()), ("failed", "proof_rejected"));

    // 7. Audit.lean non-standard axiom throwError -> failed/proof_rejected.
    let audit_src = Path::new("/tmp/proj/ProofMeshTask/Audit.lean");
    let (out, fc, _) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Audit",
        audit_src,
        "ProofMeshTask/Audit.lean",
        "/tmp/proj/ProofMeshTask/Audit.lean:14:2: error: non-standard axiom sorryAx\n",
        "",
    );
    assert_eq!((out.as_str(), fc.as_str()), ("failed", "proof_rejected"));

    // 8. Long deprecation warning preamble must NOT crowd out the actual error block.
    let mut noisy = String::new();
    for idx in 1..=25 {
        noisy.push_str(&format!(
            "/tmp/proj/ProofMeshTask/Node_n1.lean:{idx}:2: warning: `push_neg` has been deprecated. Prefer using `push Not` instead.\n\
             Hint: Replace the deprecated name with a very long multiline explanation block ({idx}).\n"
        ));
    }
    noisy.push_str(
        "/tmp/proj/ProofMeshTask/Node_n1.lean:999:4: error: type mismatch\n  expected Nat\n  got Int\n",
    );
    let (out, fc, detail) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Node_n1",
        src,
        rel,
        &noisy,
        "",
    );
    assert_eq!((out.as_str(), fc.as_str()), ("failed", "proof_rejected"));
    assert!(
        detail.contains("Node_n1.lean:999:4: error: type mismatch"),
        "expected error header preserved ahead of warnings, got:\n{detail}"
    );
    assert!(detail.contains("expected Nat") && detail.contains("got Int"));
    assert!(detail.contains("25 warning(s) omitted"));
    assert!(!detail.contains("push_neg"));

    // 9. Resource-limit error following warnings stays prioritized.
    let (out, fc, detail) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Node_n1",
        src,
        rel,
        "/tmp/proj/ProofMeshTask/Node_n1.lean:10:2: warning: unused simp arg\n\
         /tmp/proj/ProofMeshTask/Node_n1.lean:50:4: error: (kernel) excessive memory consumption detected\n",
        "",
    );
    assert_eq!(
        (out.as_str(), fc.as_str()),
        ("infra_fault", "resource_limit")
    );
    assert!(detail.contains("excessive memory consumption detected"));
    assert!(detail.contains("1 warning(s) omitted"));

    // 10. Runtime abort line (std::bad_alloc / bwrap:) following a warning on same stream.
    let (out, fc, detail) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Node_n1",
        src,
        rel,
        "/tmp/proj/ProofMeshTask/Node_n1.lean:10:2: warning: unused simp arg\n\
         terminate called after throwing an instance of 'std::bad_alloc'\n",
        "",
    );
    assert_eq!(
        (out.as_str(), fc.as_str()),
        ("infra_fault", "resource_limit")
    );
    assert!(detail.contains("std::bad_alloc"));
    assert!(detail.contains("1 warning(s) omitted"));

    // 11. Warning-only non-zero exit falls back cleanly to combined warning text.
    let (out, fc, detail) = classify_compile_failure(
        exit_status(1),
        "ProofMeshTask.Node_n1",
        src,
        rel,
        "/tmp/proj/ProofMeshTask/Node_n1.lean:10:2: warning: unused variable\n",
        "",
    );
    assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));
    assert!(detail.contains("unused variable"));
}
