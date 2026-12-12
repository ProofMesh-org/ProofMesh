use pm_executor::guard::{check_import_header, MAX_PROOF_BYTES};
use std::{
    collections::BTreeSet,
    env,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

struct Case<'a> {
    source: &'a str,
    allowed: Option<&'a [&'a str]>,
    target: Option<&'a str>,
    limit: usize,
    imports: &'a [&'a str],
    errors: &'a [&'a str],
}

fn assert_case(case: Case<'_>) {
    let names = case
        .allowed
        .map(|set| set.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>());
    let check = check_import_header(case.source, names.as_ref(), case.target, case.limit).unwrap();
    assert_eq!(check.imports, case.imports);
    assert_eq!(check.errors, case.errors);
    if let Some(python) = env::var_os("PM_GUARD_REFERENCE_PYTHON") {
        // All fixtures avoid unrelated full-file diagnostics: compare the entire
        // Python error list, without filtering errors that the Rust test missed.
        let mut child=Command::new(python).current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
            .env("PYTHONDONTWRITEBYTECODE","1").args(["-c",r#"import sys
from proofmesh.guard import check_lean_source
source = sys.stdin.buffer.read().decode()
allowed = None if sys.argv[1]=='none' else set(sys.argv[4:])
r = check_lean_source(source, allowed_imports=allowed, target_module=sys.argv[2] or None,
                      max_community_imports=int(sys.argv[3]), require_theorem=False, single_file=True)
print(*r.imports, sep='\n') if r.imports else None
print('---')
print(*r.errors, sep='\n') if r.errors else None"#]).arg(if names.is_some(){"some"}else{"none"}).arg(case.target.unwrap_or("")).arg(case.limit.to_string()).args(case.allowed.unwrap_or(&[])).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(case.source.as_bytes())
            .unwrap();
        let old = child.wait_with_output().unwrap();
        assert!(old.status.success());
        let expected: Vec<_> = check
            .imports
            .iter()
            .map(String::as_str)
            .chain(["---"])
            .chain(check.errors.iter().map(String::as_str))
            .collect();
        assert_eq!(
            String::from_utf8(old.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn input_and_header_contract() {
    for (source,imports,errors) in [
        ("",vec![],vec!["proof file is empty"]),
        ("-- import Ignored\n/- α /- β -/ γ -/\r\nimport\tMathlib.Data /- δ -/\nimport Main\nimport Statements\nimport Lib.X\nimport New.X\n",vec!["Mathlib.Data","Main","Statements","Lib.X","New.X"],vec![]),
        ("import Unknown\nimport Mathlib\n",vec!["Unknown","Mathlib"],vec!["line 1: import Unknown is not allowed"]),
        ("import Bad\n/- unmatched",vec!["Bad"],vec!["unbalanced comment in proof file","line 1: import Bad is not allowed"]),
        ("-/\nimport Mathlib",vec![],vec!["unbalanced comment in proof file","line 2: the word \"import\" appears after the import header lines"]),
        ("import Bad.Name.more-\nimport Mathlib",vec![],vec!["line 1: the word \"import\" appears after the import header lines","line 2: the word \"import\" appears after the import header lines"]),
        ("theorem goal : True := by trivial\n-- αimportβ import_ _import\n/- import Main -/",vec![],vec!["line 2: the word \"import\" appears after the import header lines","line 3: the word \"import\" appears after the import header lines"]),
        ("-- \0\r\n-- \u{2066}",vec![],vec!["proof file holds a NUL byte","proof file holds control characters","proof file holds invisible or direction-changing characters"]),
        ("-- \r",vec![],vec!["proof file holds control characters"]),
    ] {assert_case(Case{source,allowed:Some(&[]),target:None,limit:32,imports:&imports,errors:&errors});}
    let source="import Conjectures.A\nimport Conjectures.A\nimport Conjectures.B\nimport ResearchSupport.GRHSource.X\nimport Mathlib\nx\nimport Late";
    let imports = [
        "Conjectures.A",
        "Conjectures.A",
        "Conjectures.B",
        "ResearchSupport.GRHSource.X",
        "Mathlib",
    ];
    assert_case(Case {
        source,
        allowed: Some(&["Conjectures.A", "ResearchSupport.GRH"]),
        target: Some("Mathlib"),
        limit: 1,
        imports: &imports,
        errors: &[
            "line 3: import Conjectures.B is not allowed",
            "line 5: import Mathlib is not allowed",
            "community imports (2) exceed limit of 1",
            "line 7: the word \"import\" appears after the import header lines",
        ],
    });
    assert_case(Case {
        source,
        allowed: None,
        target: Some("Mathlib"),
        limit: 1,
        imports: &imports,
        errors: &[
            "community imports (2) exceed limit of 1",
            "line 7: the word \"import\" appears after the import header lines",
        ],
    });
}

#[test]
fn single_file_byte_limit_and_policy_arguments() {
    let limit = "α".repeat(MAX_PROOF_BYTES / 2);
    assert!(check_import_header(&limit, None, None, 1)
        .unwrap()
        .errors
        .is_empty());
    assert_case(Case {
        source: &(limit + "a"),
        allowed: None,
        target: None,
        limit: 1024,
        imports: &[],
        errors: &["proof file exceeds 2097152 bytes (2 MiB)"],
    });
    for invalid in [0, 1025] {
        assert_eq!(
            check_import_header("", None, None, invalid).unwrap_err(),
            "max_community_imports must be an integer from 1 to 1024"
        );
    }
}
