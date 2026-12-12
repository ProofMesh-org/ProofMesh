//! Run the offline reference comparison with `cargo test --manifest-path rust/Cargo.toml
//! -p pm-tools --test build_worker -- --include-ignored`. It compares member contents,
//! order, timestamps, mode bits and manifest fields, then executes both zipapps.
//! Engine `4408629` produced 112,620 B with Python DEFLATE versus 374,487 B
//! with ZIP_STORED. The local Client `7144f73` verified both from their own
//! manifests. This test does not install a service or contact a registry.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const ARTIFACTS: [&str; 3] = ["worker.pyz", "worker.pyz.sha256", "worker-bundle.json"];
fn project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap()
}
fn fixture(root: &Path) {
    let pkg = root.join("proofmesh");
    fs::create_dir_all(&pkg).unwrap();
    for (name, source) in [
        ("__init__", "__version__ = \"2.0\"\n"),
        ("worker", "from . import (\n    helper as h,\n    worker_version,\n)\nfrom proofmesh.absolute import answer\nimport os, sys as system\nfrom pathlib import Path\n\nTEXT = '''\nfrom .db import Private\nimport invented_third_party\n'''\n# import proofmesh.dashboard\ndef main():\n    from .nested import ok\n    print(worker_version.WORKER_VERSION, answer, h.tag, ok)\n"),
        ("helper","tag = 'fixture'\n"),("nested","ok = True\n"),("absolute","answer = 42\n"),
        ("worker_version","WORKER_VERSION = \"0.5\"\nWORKER_PROTOCOL = 7\n"),
        ("dashboard","raise AssertionError('must not ship')\n"),
    ] { fs::write(pkg.join(format!("{name}.py")),source).unwrap(); }
}
fn run(root: &Path, out: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_build-worker"))
        .args(["--root"])
        .arg(root)
        .arg("--out")
        .arg(out)
        .args(args)
        .output()
        .unwrap()
}
fn success(output: Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn verify_digest(path: &Path) -> Value {
    let manifest: Value =
        serde_json::from_slice(&fs::read(path.join(ARTIFACTS[2])).unwrap()).unwrap();
    let bytes = fs::read(path.join(ARTIFACTS[0])).unwrap();
    let sha = hex::encode(Sha256::digest(&bytes));
    assert_eq!(
        manifest["files"]["worker.pyz"],
        json!({"sha256":sha,"size":bytes.len()})
    );
    assert_eq!(
        fs::read_to_string(path.join(ARTIFACTS[1])).unwrap(),
        format!("{sha}\n")
    );
    manifest
}
#[test]
fn synthetic_graph_is_reproducible_and_keeps_launch_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fixture(root);
    let data = root.join("runtime.json");
    fs::write(
        &data,
        r#"{"backend":"mock","tier":"heavy","images":{"l1":"fixture"}}"#,
    )
    .unwrap();
    let a = root.join("first");
    let b = root.join("second");
    let options = [
        "--worker-version",
        "测试😀",
        "--runtime-json",
        data.to_str().unwrap(),
    ];
    let report = success(run(root, &a, &options));
    success(run(root, &b, &options));
    for artifact in ARTIFACTS {
        assert_eq!(
            fs::read(a.join(artifact)).unwrap(),
            fs::read(b.join(artifact)).unwrap()
        );
    }
    assert_eq!(report, verify_digest(&a));
    assert_eq!(report["protocol"], json!({"min":7,"max":7}));
    assert_eq!(
        report["modules"],
        json!([
            "__init__",
            "absolute",
            "helper",
            "nested",
            "worker",
            "worker_version"
        ])
    );
    assert_eq!(
        report["argv"],
        json!([
            "{python}",
            "-I",
            "{artifact}",
            "--url",
            "{host}",
            "--token-file",
            "{token_file}",
            "--dev-mock",
            "--tier",
            "heavy"
        ])
    );
    let mut zip = zip::ZipArchive::new(fs::File::open(a.join("worker.pyz")).unwrap()).unwrap();
    let mut version = String::new();
    zip.by_name("proofmesh/worker_version.py")
        .unwrap()
        .read_to_string(&mut version)
        .unwrap();
    assert!(version.contains(r#"WORKER_VERSION = "\u6d4b\u8bd5\ud83d\ude00""#));
    let override_file = root.join("argv.json");
    fs::write(&override_file, "[\"{python}\",\"custom\"]").unwrap();
    fs::write(&data, r#"{"tier":"invalid"}"#).unwrap();
    let report = success(run(
        root,
        &b,
        &[
            "--runtime-json",
            data.to_str().unwrap(),
            "--argv-json",
            override_file.to_str().unwrap(),
        ],
    ));
    assert_eq!(report["argv"], json!(["{python}", "custom"]));
    assert_eq!(report["runtime"]["tier"], "invalid");
}
#[test]
fn gates_bad_inputs_before_replacing_previous_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fixture(root);
    let out = root.join("out");
    success(run(root, &out, &[]));
    let original = ARTIFACTS.map(|name| fs::read(out.join(name)).unwrap());
    let code = root.join("proofmesh/helper.py");
    for (source, message) in [
        ("if True: from . import dashboard", "Host-only"),
        ("import json; import third_party", "non-stdlib"),
        ("from imaginary.client import send", "non-stdlib"),
        ("import annotationlib", "non-stdlib"),
        ("from compression import zstd", "non-stdlib"),
        ("import asyncore", "non-stdlib"),
    ] {
        fs::write(&code, source).unwrap();
        let bad = run(root, &out, &[]);
        assert_eq!(bad.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&bad.stderr).contains(message));
    }
    fs::write(&code, "tag='ok'\n").unwrap();
    let data = root.join("bad.json");
    for (option, raw, reason) in [
        ("--runtime-json", r#"{"tier":"gpu"}"#, "tier"),
        ("--argv-json", "[]", "argv-json"),
        ("--argv-json", "[1]", "argv-json"),
    ] {
        fs::write(&data, raw).unwrap();
        let bad = run(root, &out, &[option, data.to_str().unwrap()]);
        assert_eq!(bad.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&bad.stderr).contains(reason));
    }
    for (index, name) in ARTIFACTS.iter().enumerate() {
        assert_eq!(fs::read(out.join(name)).unwrap(), original[index]);
    }
}

#[test]
#[ignore = "requires a local Python 3.11+ interpreter for the reference builder and zipapp execution"]
fn compare_real_and_synthetic_bundles_with_python() {
    let tmp = tempfile::tempdir().unwrap();
    let synth = tmp.path().join("synthetic");
    fixture(&synth);
    fs::create_dir(synth.join("scripts")).unwrap();
    fs::copy(
        project().join("scripts/build_worker.py"),
        synth.join("scripts/build_worker.py"),
    )
    .unwrap();
    let python = std::env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    for (label, root) in [("real", project()), ("synthetic", synth)] {
        let old = tmp.path().join(format!("{label}-old"));
        let new = tmp.path().join(format!("{label}-new"));
        let repeat = tmp.path().join(format!("{label}-repeat"));
        let reference = Command::new(&python)
            .arg("-I")
            .arg(root.join("scripts/build_worker.py"))
            .arg("--out")
            .arg(&old)
            .output()
            .unwrap();
        success(reference);
        success(run(&root, &new, &[]));
        success(run(&root, &repeat, &[]));
        for name in ARTIFACTS {
            assert_eq!(
                fs::read(new.join(name)).unwrap(),
                fs::read(repeat.join(name)).unwrap()
            );
        }
        let mut a = verify_digest(&old);
        let mut b = verify_digest(&new);
        a.as_object_mut().unwrap().remove("files");
        b.as_object_mut().unwrap().remove("files");
        assert_eq!(a, b);
        let cmp = Command::new(&python)
            .args([
                "-I",
                "-c",
                r#"
from zipfile import ZipFile, ZIP_DEFLATED, ZIP_STORED
import sys
with ZipFile(sys.argv[1]) as old, ZipFile(sys.argv[2]) as new:
    assert old.namelist() == new.namelist()
    for a,b in zip(old.infolist(), new.infolist()):
        assert old.read(a) == new.read(b), a.filename
        assert a.date_time == b.date_time == (1980,1,1,0,0,0)
        assert (a.external_attr >> 16) & 0o777 == (b.external_attr >> 16) & 0o777 == 0o644
        assert a.compress_type == ZIP_DEFLATED and b.compress_type == ZIP_STORED
"#,
            ])
            .arg(old.join("worker.pyz"))
            .arg(new.join("worker.pyz"))
            .output()
            .unwrap();
        assert!(
            cmp.status.success(),
            "{}",
            String::from_utf8_lossy(&cmp.stderr)
        );
        for flag in ["--version", "--help"] {
            let launch = |dir: &Path| {
                Command::new(&python)
                    .arg("-I")
                    .arg(dir.join("worker.pyz"))
                    .arg(flag)
                    .current_dir(tmp.path())
                    .output()
                    .unwrap()
            };
            let a = launch(&old);
            let b = launch(&new);
            assert!(a.status.success());
            assert!(b.status.success(), "{}", String::from_utf8_lossy(&b.stderr));
            assert_eq!(a.stdout, b.stdout);
        }
    }
}
