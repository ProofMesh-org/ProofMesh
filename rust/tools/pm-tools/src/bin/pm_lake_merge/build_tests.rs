//! Exercise the verify pipeline with a compiler that controls the exact point
//! at which another build or a baseline update can intervene.
use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let input = root.join("input.ndjson");
    fs::write(&input, r#"{"kind":"header","format_version":1,"task_id":"L-cache","merge_version":1,"module_name":"Demo.Task","frozen_statement":"theorem demo_root : True","imports":["Init"],"allowed_imports":["Init"],"shared_prelude":""}
{"kind":"node","id":"root","seq":1,"root":true,"statement":"theorem demo_root : True","imports":["Init"],"deps":[],"children":[],"body":"by trivial","helpers":"","decomposed":false}
"#).unwrap();
    export_ndjson_to_project(
        &input,
        &root.join("project"),
        &ExportOptions {
            toolchain: DEFAULT_TOOLCHAIN.into(),
            mathlib_rev: None,
        },
    )
    .unwrap();
    for release in ["A", "B"] {
        fs::create_dir(root.join(release)).unwrap();
        fs::write(root.join(release).join("Base.olean"), release).unwrap();
    }
    symlink("A", root.join("current")).unwrap();
    symlink("B", root.join("other")).unwrap();

    let lean = root.join("lean");
    fs::write(
        &lean,
        r#"#!/bin/sh
set -eu
root=${0%/*}
echo "$LEAN_PATH" >> "$root/paths"
if [ "$1" = --version ]; then echo 'Lean test'; exit 0; fi
while [ "$1" != -o ]; do shift; done
out=$2
if [ -f "$root/swap" ]; then
    rm "$root/swap" "$root/current"
    ln -s B "$root/current"
fi
base=${LEAN_PATH#*:}
cat "${base%%:*}/Base.olean" > "$out"
case "$out" in
    */Audit.olean)
        if [ -x "$root/contender" ]; then
            # Disarm before invoking the child so a locking regression cannot recurse.
            mv "$root/contender" "$root/running"
            PM_TEST_CONTENDER_ROOT="$root" "$root/running" --exact build_tests::audit_contender
        fi
        if [ -f "$root/mutate" ]; then printf C > "$root/A/Base.olean"; fi
        echo 'PM_MULTI_MERGE_AUDIT_OK {"target":"demo_root","axioms":["propext"]}'
        ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(lean, fs::Permissions::from_mode(0o755)).unwrap();
    tmp
}

fn options(root: &Path, cached: bool) -> VerifyOptions {
    let flags = BTreeMap::from([
        ("--lean-bin".into(), root.join("lean").display().to_string()),
        (
            "--lean-path".into(),
            format!("{0}/current:{0}/other", root.display()),
        ),
        ("--sandbox".into(), "direct-unsafe".into()),
        ("--jobs".into(), "1".into()),
        ("--module-timeout-secs".into(), "15".into()),
        ("--baseline-manifest-sha256".into(), "a".repeat(64)),
    ]);
    build_verify_opts(&flags, vec![], cached.then(|| root.join("cache"))).unwrap()
}

fn verify(root: &Path, build: &str, cached: bool) -> Result<VerifyOutcome, String> {
    let project = root.join("project");
    let opts = options(root, cached);
    let baseline = opts.resolve_lean_path(&project)?;
    verify_exported_project(&project, &root.join(build), &opts, &baseline)
}

#[test]
fn audit_contender() {
    let Some(root) = std::env::var_os("PM_TEST_CONTENDER_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let build = root.join("build").canonicalize().unwrap();
    assert_eq!(root.join("alias").canonicalize().unwrap(), build);
    assert_eq!(fs::read_dir(root.join("cache/v2")).unwrap().count(), 0);
    let busy = format!("--build-dir {} is already in use", build.display());
    for cached in [false, true] {
        let err = verify(root, "alias", cached).unwrap_err();
        assert!(err.contains(&busy), "{err}");
    }
    // An exact test filter matching zero tests also exits successfully.
    fs::write(root.join("contended"), []).unwrap();
}

#[test]
fn build_directory_alias_contends_through_audit_and_releases_afterward() {
    let tmp = fixture();
    let root = tmp.path();
    fs::create_dir(root.join("build")).unwrap();
    symlink("build", root.join("alias")).unwrap();
    // The mock audit synchronously runs the contender in another process.
    // It cannot return its verdict until both lock attempts have finished.
    symlink(std::env::current_exe().unwrap(), root.join("contender")).unwrap();
    let first = verify(root, "build", true).unwrap();
    assert_eq!(first.receipt_payload.outcome, "passed", "{first:?}");
    assert!(root.join("contended").is_file());
    assert_eq!(verify(root, "alias", true).unwrap().modules_cached, 3);
    assert_eq!(
        fs::read(root.join("build/ProofMeshTask/Root.olean")).unwrap(),
        b"A"
    );
}

#[test]
fn release_swap_after_fingerprinting_cannot_redirect_lean_or_poison_a_warm_hit() {
    let tmp = fixture();
    let root = tmp.path();
    fs::write(root.join("swap"), []).unwrap();
    let first = verify(root, "build", true).unwrap();
    assert_eq!(first.receipt_payload.outcome, "passed");
    assert_eq!(first.modules_cached, 0);
    assert_eq!(fs::read_link(root.join("current")).unwrap(), Path::new("B"));
    let expected = format!(
        "{0}/build:{0}/A:{0}/B",
        root.canonicalize().unwrap().display()
    );
    let paths = fs::read_to_string(root.join("paths")).unwrap();
    assert!(paths.lines().count() > first.modules_total);
    assert!(paths.lines().all(|path| path == expected), "{paths}");

    // The next build sees B, and switching back to A restores only A's bytes.
    assert_eq!(verify(root, "next", true).unwrap().modules_cached, 0);
    assert_eq!(
        fs::read(root.join("next/ProofMeshTask/Root.olean")).unwrap(),
        b"B"
    );
    fs::remove_file(root.join("current")).unwrap();
    symlink("A", root.join("current")).unwrap();
    assert_eq!(verify(root, "warm", true).unwrap().modules_cached, 3);
    assert_eq!(
        fs::read(root.join("warm/ProofMeshTask/Root.olean")).unwrap(),
        b"A"
    );
}

#[test]
fn baseline_mutation_during_audit_discards_all_pending_stores() {
    let tmp = fixture();
    let root = tmp.path();
    fs::write(root.join("mutate"), []).unwrap();
    let err = verify(root, "build", true).unwrap_err();
    assert!(err.contains("environment changed"), "{err}");
    assert_eq!(fs::read_dir(root.join("cache/v2")).unwrap().count(), 0);
    fs::remove_file(root.join("mutate")).unwrap();
    assert_eq!(verify(root, "build", true).unwrap().modules_cached, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_mounts_and_environment_use_the_same_pinned_directories() {
    let tmp = fixture();
    let root = tmp.path();
    let opts = options(root, true);
    let project = root.join("project");
    let build = root.join("build");
    let baseline = opts.resolve_lean_path(&project).unwrap();
    fs::remove_file(root.join("current")).unwrap();
    let path = baseline.joined(Some(&build)).unwrap();
    let args = sandbox::build_bwrap_args(&opts.lean_bin, &[], &project, &build, &path, None, &[]);
    let args: Vec<_> = args.iter().map(|s| s.to_str().unwrap()).collect();
    for release in ["A", "B"] {
        let dir = root.join(release).canonicalize().unwrap();
        let name = dir.to_str().unwrap();
        assert!(path.split(':').any(|p| p == name));
        if dir.starts_with("/tmp") {
            assert!(args.windows(3).any(|w| w == ["--ro-bind", name, name]));
        }
    }
    assert!(args
        .windows(3)
        .any(|w| w == ["--setenv", "LEAN_PATH", &path]));
}
