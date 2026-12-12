use pm_domain::goldbach_sources::{submission_sources, BundleError::*, FILE_LIMIT, TOTAL_LIMIT};
const TARGET: &str = "lean/Conjectures/Demo/Bundle.lean";
const MODULE: &str = "Conjectures.Demo.Bundle";
fn merged(witness: bool) -> String {
    let contract = if witness {
        " (witness : (\n  True\n) → True := fun _ => True.intro) : Prop :=\n  (fun {p : Prop} (_ : p → True) => p) witness"
    } else {
        " : Prop :=\n  True"
    };
    let mut source=format!("import Init\nsection\nnamespace ProofMesh.Shared\n/- licensing -/\nend ProofMesh.Shared\nend\n\nsection\nprivate abbrev proofMeshRootFrozenContract{contract}\nend\n\n");
    for (name, proof) in [
        ("first", "True.intro"),
        ("second", "ProofMesh.Node_first.goal"),
    ] {
        source.push_str(&format!("section\nnamespace ProofMesh.Node_{name}\nprivate abbrev proofMeshFrozenType : Prop :=\n  True\nsection ProofMeshHelpers\n/- /- nested -/\nend ProofMesh.Node_{name}\nend\n\n{}\n-/\ntheorem goal : True :=\n  {proof}\nend ProofMeshHelpers\nexample : proofMeshFrozenType := @goal\nend ProofMesh.Node_{name}\nend\n\n","α".repeat(60_000)));
    }
    source.push_str(&format!("section\ntheorem {MODULE} : True :=\n  ProofMesh.Node_second.goal\nend\n\nexample : proofMeshRootFrozenContract := @{MODULE}\n"));
    source
}
#[test]
fn preserves_bytes_and_import_order() {
    for witness in [false, true] {
        let source = merged(witness);
        let files = submission_sources(TARGET, &source, "source").unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].0, "lean/Conjectures/Demo/Bundle/Part1.lean");
        assert!(files[1]
            .1
            .starts_with("import Conjectures.Demo.Bundle.Part1\n\n"));
        assert_eq!(files[2].0, TARGET);
        assert!(files[2]
            .1
            .starts_with("import Init\nimport Conjectures.Demo.Bundle.Part2\n"));
        assert!(files[2].1.contains("/- licensing -/"));
        assert!(files[2].1.contains("proofMeshRootFrozenContract"));
        assert!(files.iter().all(|(_, s)| s.len() <= FILE_LIMIT));
        assert_eq!(
            files
                .iter()
                .map(|(_, s)| s.matches('α').count())
                .sum::<usize>(),
            120_000
        );
        assert_eq!(submission_sources(TARGET, &source, "lean").unwrap(), files);
        assert_eq!(
            submission_sources(TARGET, &source, "kproof").unwrap(),
            [(TARGET.into(), source)]
        );
    }
}
#[test]
fn invalid_paths_and_byte_limits() {
    for bad in [
        "/lean/X.lean",
        "lean/../X.lean",
        "lean/X\\Y.lean",
        "lean/X.olean",
        "lean//X.lean",
    ] {
        assert_eq!(submission_sources(bad, "x", "source"), Err(Target));
    }
    let exact = "α".repeat(FILE_LIMIT / 2);
    assert_eq!(
        submission_sources(TARGET, &exact, "source").unwrap()[0].1,
        exact
    );
    assert_eq!(
        submission_sources(TARGET, &(exact + "0"), "source"),
        Err(Shape)
    );
    assert_eq!(
        submission_sources(TARGET, &"x".repeat(2 * 1024 * 1024 + 1), "kproof"),
        Err(CertificateSize)
    );
    assert_eq!(
        submission_sources(TARGET, &"x".repeat(TOTAL_LIMIT + 1), "source"),
        Err(Budget)
    );
}
#[test]
fn reject_incomplete_or_unsplittable_merges() {
    let source = merged(false);
    for (modified, expected) in [
        (
            source.replace("/- licensing -/", "\"hidden command\""),
            Prelude,
        ),
        (
            source.replace("/- licensing -/", "private def localOnly := 0"),
            Prelude,
        ),
        (
            source.replace("end ProofMesh.Node_first\nend\n\nsection", "end\n\nsection"),
            Shape,
        ),
        (source.replace("Node_second", "Node_first"), Shape),
        (source.replace("True.intro", "True.intro /-"), Shape),
        (source.replace("α", "αα"), NodeSize),
        (
            source.replace(
                "  ProofMesh.Node_second.goal",
                &format!("  /- {} -/ True.intro", "a".repeat(FILE_LIMIT)),
            ),
            RootSize,
        ),
        (source.replace("theorem goal", "-- theorem goal"), Shape),
        (
            source.replace(
                "example : proofMeshRootFrozenContract",
                "-- example : proofMeshRootFrozenContract",
            ),
            Shape,
        ),
    ] {
        assert_eq!(
            submission_sources(TARGET, &modified, "source").unwrap_err(),
            expected
        );
    }
}

#[test]
#[ignore = "requires Lean 4.36 and a local reference checkout via PM_REFERENCE_ROOT and PM_REFERENCE_PYTHON"]
fn compare_and_compile_synthetic_bundles() {
    use std::{env, fs, path::PathBuf, process::Command};
    let reference = env::var_os("PM_REFERENCE_ROOT").unwrap();
    let python = env::var_os("PM_REFERENCE_PYTHON").unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    for witness in [false, true] {
        let dir = env::current_exe()
            .unwrap()
            .with_file_name(format!("pm-bundle-{}-{witness}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let _cleanup = Cleanup(dir.clone());
        let source = merged(witness);
        let files = submission_sources(TARGET, &source, "source").unwrap();
        fs::write(dir.join("input.txt"), source).unwrap();
        for (name, bytes) in &files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let compare = Command::new(&python)
            .current_dir(&reference)
            .args([
                "-B",
                "-c",
                r#"import sys
from pathlib import Path
from proofmesh.goldbach_sources import submission_sources
root=Path(sys.argv[1])
files=submission_sources(sys.argv[2],(root/'input.txt').read_text(encoding='utf8'),'source')
assert list(files)==sys.argv[3:]
assert all((root/path).read_bytes()==data for path,data in files.items())"#,
            ])
            .arg(&dir)
            .arg(TARGET)
            .args(files.iter().map(|(name, _)| name))
            .status()
            .unwrap();
        assert!(compare.success());
        if let Some(cli) = env::var_os("PM_OFFICIAL_CLI_ROOT") {
            let check=Command::new(&python).current_dir(cli).args(["-B","-c",r#"import sys,subprocess
from pathlib import Path
from goldbach_cli import __version__,lean_guard
assert __version__=='2.8.0'
root=Path(sys.argv[1])
def git(*args):
    return subprocess.check_output(['git','-c','user.name=Fixture','-c','user.email=fixture@example.invalid',*args],cwd=root,text=True).strip()
git('init','-q');git('commit','--allow-empty','-qm','Base');base=git('rev-parse','HEAD')
git('add','lean');git('commit','-qm','Bundle')
gap={'file':sys.argv[2],'module':'Conjectures.Demo.Bundle','imports':['Init']}
actual=lean_guard.read_submission_sources(root,base,git('rev-parse','HEAD'),gap,'prove')
assert actual=={name:(root/name).read_bytes() for name in sys.argv[3:]}"#]).arg(&dir).arg(TARGET).args(files.iter().map(|(name,_)|name)).status().unwrap();
            assert!(check.success());
        }
        let root = dir.join("lean");
        for (name, _) in files {
            let file = PathBuf::from(name.strip_prefix("lean/").unwrap());
            let result = Command::new("lean")
                .current_dir(&root)
                .env("LEAN_PATH", &root)
                .arg("-o")
                .arg(file.with_extension("olean"))
                .arg(file)
                .status()
                .unwrap();
            assert!(result.success());
        }
    }
}

#[test]
fn count_includes_the_entry_module() {
    let template = merged(false);
    let start = template
        .find("section\nnamespace ProofMesh.Node_first")
        .unwrap();
    let end = template
        .find("section\nnamespace ProofMesh.Node_second")
        .unwrap();
    let root = template.find("section\ntheorem Conjectures").unwrap();
    let mut text = template[..start].to_owned();
    for i in 0..127 {
        text.push_str(&template[start..end].replace("Node_first", &format!("Node_Child{i}")));
    }
    let entry = template[root..].replace("Node_second", "Node_Child0");
    let n = text.len();
    text.push_str(&entry);
    assert_eq!(
        submission_sources(TARGET, &text, "source").unwrap().len(),
        128
    );
    text.truncate(n);
    text.push_str(&template[start..end]);
    text.push_str(&entry);
    assert!(text.len() < TOTAL_LIMIT);
    assert_eq!(
        submission_sources(TARGET, &text, "source").unwrap_err(),
        Budget
    );
}

#[test]
fn quoted_text_cannot_create_or_close_sections() {
    for literal in [
        "\"end ProofMesh.Node_first\"",
        "r##\"/-\nend ProofMesh.Node_first\nend\n\n\"##",
        "«/- nested»",
        "'\"'",
    ] {
        let source = merged(false).replace(
            "theorem goal :",
            &format!("private def marker := {literal}\ntheorem goal :"),
        );
        let files = submission_sources(TARGET, &source, "source").unwrap();
        assert!(files[0].1.contains(literal));
    }
}
