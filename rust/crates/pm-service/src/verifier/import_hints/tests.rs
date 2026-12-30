use super::*;
use crate::verifier::assembly::assemble_leaf_obligation;
use serde_json::json;

const CORE: &[(&str, &str)] = &[
    ("True", "by trivial"),
    ("2 + 2 = 4", "by rfl"),
    ("∀ n : Nat, n < n + 1", "by intro n; omega"),
    ("∀ n : Nat, 0 + n = n", "by simp"),
    ("∀ a b : Nat, a + b = b + a", "by exact Nat.add_comm"),
];
const TACTICS: &[(&str, &str, &str)] = &[
    (
        "Mathlib.Tactic.Ring",
        "∀ n : Nat, (n + 1) * (n + 1) = n*n + 2*n + 1",
        "by intro n; ring",
    ),
    (
        "Mathlib.Tactic.Linarith",
        "∀ n : Int, n ≤ 1 → n ≤ 2",
        "by intro n h; linarith",
    ),
    ("Mathlib.Tactic.NormNum", "2 + 2 = 4", "by norm_num"),
];
const PRIME_GOAL: (&str, &str) = ("Nat.Prime 2", "by exact Nat.prime_two");

fn leaf(statement: &str) -> LeafVerificationContext {
    LeafVerificationContext {
        node_id: "n".into(),
        task_imports: vec!["Mathlib".into()],
        statement: statement.into(),
        ..Default::default()
    }
}

fn advice(ctx: &LeafVerificationContext, helpers: &str, proof: &str) -> ImportHint {
    let (effective, allowed) = leaf_imports(ctx, None).unwrap();
    analyze_effective_imports(&effective, &allowed, ctx, helpers, proof).unwrap()
}

#[test]
fn init_vocabulary_includes_omega_and_ignores_comment_and_literal_contents() {
    for &(statement, proof) in CORE.iter().chain(&[
        ("theorem goal (n : Nat) : n = n", "by rfl -- ring"),
        ("True", "/-- Nat.Prime /- ring -/ -/ by trivial"),
        (r#""Finset" = "Finset""#, "by rfl"),
        (r##"r#"ring"# = "ring""##, "by rfl"),
    ]) {
        let hint = advice(&leaf(statement), "", proof);
        assert_eq!(json!(hint)["suggested_imports"], json!([]), "{proof}");
        assert!(hint.broad_mathlib_root);
    }
}

#[test]
fn unknown_or_mathlib_syntax_anywhere_precludes_init_advice() {
    for token in [
        "ring",
        "ring_nf",
        "linarith",
        "norm_num",
        "simp [Nat.Prime]",
        "Finset",
        "Real",
        "Complex",
        "Filter.Tendsto",
        "Topology",
        "MeasureTheory",
        "ℝ",
        "ℕ",
        "∑",
        "«ring»",
        "Nat.unknown",
        "someNewTactic",
        "/- unclosed",
        r#"s!"{Nat.Prime}""#,
    ] {
        let ctx = leaf("True");
        assert!(
            advice(&ctx, "", &format!("by {token}"))
                .suggested_imports
                .is_none(),
            "{token}"
        );
        assert!(advice(&leaf(token), "", "by trivial")
            .suggested_imports
            .is_none());
        assert!(advice(&ctx, token, "by trivial")
            .suggested_imports
            .is_none());
        let mut ctx = ctx;
        ctx.shared_prelude = token.into();
        assert!(advice(&ctx, "", "by trivial").suggested_imports.is_none());
    }
}

#[test]
fn precise_suggestions_require_context_and_never_drop_dependency_imports() {
    for &(module, statement, proof) in TACTICS {
        let mut ctx = leaf(statement);
        assert!(advice(&ctx, "", proof).suggested_imports.is_none());
        ctx.task_imports.push(module.into());
        assert_eq!(advice(&ctx, "", proof).suggested_imports.unwrap(), [module]);
    }
    let mut ctx = leaf(PRIME_GOAL.0);
    ctx.allowed_imports = vec![PRIME.into()];
    assert!(advice(&ctx, "", PRIME_GOAL.1).suggested_imports.is_none());
    ctx.node_imports = vec!["Mathlib".into()];
    ctx.task_imports = vec![PRIME.into()];
    assert_eq!(
        advice(&ctx, "", PRIME_GOAL.1).suggested_imports.unwrap(),
        [PRIME]
    );
    ctx.task_imports.clear();
    ctx.deps = vec![LeafDependencyStatement {
        node_id: "d".into(),
        statement: "True".into(),
        imports: vec![PRIME.into(), "Mathlib.Tactic.Ring".into()],
    }];
    assert_eq!(
        advice(&ctx, "", PRIME_GOAL.1).suggested_imports.unwrap(),
        [PRIME, "Mathlib.Tactic.Ring"]
    );
    ctx.deps[0].statement = "Filter.Tendsto".into();
    assert!(advice(&ctx, "", PRIME_GOAL.1).suggested_imports.is_none());
    ctx.deps[0].statement = "True".into();
    ctx.deps[0].imports = vec!["Mathlib".into()];
    let (effective, allowed) = leaf_imports(&ctx, Some(&[])).unwrap();
    let hint = analyze_effective_imports(&effective, &allowed, &ctx, "", "by trivial").unwrap();
    assert!(hint.hint.contains("dependency"));
    assert!(hint.suggested_imports.is_none());
}

#[test]
fn explicit_imports_and_authoritative_permissions_are_distinct() {
    let mut ctx = leaf("True");
    for list in [vec![], vec![PRIME.into()]] {
        let (effective, allowed) = leaf_imports(&ctx, Some(&list)).unwrap();
        assert!(analyze_effective_imports(&effective, &allowed, &ctx, "", "by trivial").is_none());
    }
    for bad in ["Secret", "Mathlib..Ring", "MathlibX", "auto"] {
        assert!(leaf_imports(&ctx, Some(&[bad.into()])).is_err());
    }
    ctx.task_imports = vec![PRIME.into()];
    assert!(leaf_imports(&ctx, Some(&["Mathlib".into()])).is_err());
    assert!(leaf_imports(&ctx, Some(&["Mathlib.Tactic.Ring".into()])).is_err());
    let allowed = BTreeSet::from([PRIME.to_owned()]);
    let effective = BTreeSet::from(["Mathlib".into(), "Secret".into()]);
    assert!(candidate(&effective, &allowed, &ctx, "", "by trivial").is_none());
}

#[test]
fn inspect_single_leaf_resolves_the_same_inheritance_and_dependencies() {
    let task = TaskRecord {
        backend: "lean".into(),
        imports: vec!["Mathlib".into()],
        ..Default::default()
    };
    let mut node = NodeSummaryRecord {
        node_id: "n".into(),
        statement: "True".into(),
        ..Default::default()
    };
    assert_eq!(
        node_hint(&task, &node, &[]).unwrap().suggested_imports,
        Some(vec![])
    );
    node.imports = vec![PRIME.into()];
    assert!(node_hint(&task, &node, &[]).is_none());
    node.depends_on.push("d".into());
    assert!(node_hint(&task, &node, &[]).is_none());
    let dep = NodeSummaryRecord {
        node_id: "d".into(),
        imports: vec!["Mathlib".into()],
        ..Default::default()
    };
    assert!(node_hint(&task, &node, &[dep])
        .unwrap()
        .suggested_imports
        .is_none());
}

/// Set PM_TEST_LEAN to the Lean 4.36 executable and LEAN_PATH to compiled Mathlib
/// and its packages. Only compile these fixed fixtures, never user submissions.
#[test]
#[ignore = "needs Lean 4.36 and compiled Mathlib, ~7 GiB peak RSS"]
fn real_lean_cold_imports() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let lean = std::env::var("PM_TEST_LEAN").unwrap();
    let version = Command::new(&lean).arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&version.stdout).contains("version 4.36.0,"));
    let run = |source: &str, success: bool| {
        let start = Instant::now();
        let mut child = Command::new(&lean)
            .args([
                "-M",
                "8192",
                "-j",
                "1",
                "-DmaxHeartbeats=400000",
                "-DautoImplicit=false",
                "--stdin",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(source.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let elapsed = start.elapsed().as_millis();
        assert_eq!(output.status.success(), success, "{output:?}");
        if !success {
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("Nat.Prime"),
                "{output:?}"
            );
        }
        elapsed
    };

    for &(module, statement, proof) in TACTICS {
        let mut ctx = leaf(statement);
        ctx.task_imports.push(module.into());
        let suggested = advice(&ctx, "", proof).suggested_imports.unwrap();
        let assembled = assemble_leaf_obligation(&ctx, proof, "", Some(&suggested)).unwrap();
        run(&assembled.source, true);
    }

    for (label, goals) in [("Init", CORE), (PRIME, std::slice::from_ref(&PRIME_GOAL))] {
        let build = |broad: bool| {
            let mut file = String::new();
            for (index, &(stmt, proof)) in goals.iter().enumerate() {
                let mut ctx = leaf(stmt);
                ctx.node_id = format!("fixture{index}");
                ctx.node_imports = vec!["Mathlib".into()];
                if label == PRIME {
                    ctx.task_imports = vec![PRIME.into()];
                }
                let suggested = advice(&ctx, "", proof).suggested_imports.unwrap();
                let imports = if broad && index == 0 {
                    None
                } else {
                    Some(suggested.as_slice())
                };
                let assembled = assemble_leaf_obligation(&ctx, proof, "", imports).unwrap();
                file.push_str(&assembled.source);
                file.push_str(&format!(
                    "#print axioms ProofMesh.Node_fixture{index}.goal\n"
                ));
            }
            file
        };
        let root = build(true);
        let narrow = build(false);
        assert_eq!(
            root.strip_prefix("import Mathlib\n").unwrap(),
            narrow
                .strip_prefix(&format!("import {PRIME}\n"))
                .unwrap_or(&narrow)
        );
        if label == PRIME {
            run(
                narrow.strip_prefix(&format!("import {PRIME}\n")).unwrap(),
                false,
            );
        }
        for pair in 0..3 {
            let (broad_ms, precise_ms) = if pair % 2 == 0 {
                (run(&root, true), run(&narrow, true))
            } else {
                let precise = run(&narrow, true);
                (run(&root, true), precise)
            };
            eprintln!("{label} pair {pair}: root {broad_ms} ms, precise {precise_ms} ms");
        }
    }
}
