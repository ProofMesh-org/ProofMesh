//! Current Git index, independent of the historical #493 and #499 snapshots.
use regex::Regex;
use std::{collections::BTreeSet, fs, path::Path, process::Command, sync::LazyLock};

const MANIFEST: &str = include_str!("../../../../docs/505-python-residual.tsv");
const HEADER: &str = "path\tcategory\towner\tretirement_precondition";

fn inventory(text: &str, tracked: &BTreeSet<&str>) -> Result<usize, String> {
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err("invalid header".into());
    }
    let mut listed = BTreeSet::new();
    for row in lines {
        let fields: Vec<_> = row.split('\t').collect();
        let [path, category, owner, condition] = fields.as_slice() else {
            return Err(format!("invalid row: {row}"));
        };
        if !path.ends_with(".py")
            || !matches!(
                *category,
                "worker_zipapp"
                    | "legacy_test"
                    | "pg_reader_migration"
                    | "goldbach_gateway"
                    | "maintenance_script"
                    | "participant_e2e"
                    | "cli_retained"
                    | "legacy_runtime"
            )
            || !owner.split('/').all(|s| {
                s.strip_prefix('#')
                    .is_some_and(|id| id.parse::<u32>().is_ok())
            })
            || matches!(condition.trim(), "" | "-")
        {
            return Err(format!("invalid classification: {row}"));
        }
        if !listed.insert(*path) {
            return Err(format!("duplicate: {path}"));
        }
    }
    if listed != *tracked {
        return Err(format!(
            "unregistered: {:?}, stale: {:?}",
            tracked.difference(&listed).collect::<Vec<_>>(),
            listed.difference(tracked).collect::<Vec<_>>()
        ));
    }
    Ok(listed.len())
}

fn files() -> String {
    let out = Command::new("git")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
        .args(["ls-files", "-z"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn tracked_python_matches_manifest() {
    let files = files();
    let tracked = files
        .split_terminator('\0')
        .filter(|p| p.ends_with(".py"))
        .collect();
    println!(
        "{} tracked Python files",
        inventory(MANIFEST, &tracked).unwrap()
    );
}

#[test]
fn detects_drift_and_invalid_metadata() {
    let tracked = BTreeSet::from(["a.py"]);
    let good = format!("{HEADER}\na.py\tlegacy_test\t#499\tport fixture");
    assert_eq!(inventory(&good, &tracked), Ok(1));
    let drift = inventory(&good.replace("a.py", "b.py"), &tracked).unwrap_err();
    assert!(drift.contains("unregistered: [\"a.py\"]") && drift.contains("stale: [\"b.py\"]"));
    for bad in [
        good.replace("#499", ""),
        good.replace("legacy_test", "unknown"),
        good.replace("port fixture", " "),
        format!("{good}\n{}", good.lines().last().unwrap()),
    ] {
        assert!(inventory(&bad, &tracked).is_err());
    }
}

const CRATES: &[&str] = &[
    "rust/crates/pm-host/",
    "rust/crates/pm-worker/",
    "rust/tools/pm-tools/",
    "rust/tools/pm-sqlite-import/",
];

fn runtime_file(path: &str) -> bool {
    if matches!(
        path,
        "deploy/Dockerfile.verifier" | "deploy/verifier/Dockerfile"
    ) {
        return false;
    }
    path.starts_with("deploy/pm-host")
        || path.rsplit('/').next().unwrap().starts_with("Dockerfile")
        || matches!(path, "rust/Cargo.toml" | "rust/Cargo.lock")
        || CRATES.iter().any(|prefix| {
            path.strip_prefix(prefix).is_some_and(|p| {
                matches!(p, "Cargo.toml" | "build.rs")
                    || (p.starts_with("src/") && p.ends_with(".rs"))
            })
        })
}

// Keep exceptions local to existing compatibility probes, never a whole Rust binary.
fn forbidden(path: &str, line: &str) -> bool {
    static PY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:libpython|python|pypy|pip|pyo3|cpython|rustpython|virtualenv)[\d.]*\b|\.py[zc]?\b").unwrap()
    });
    let line = line.trim();
    if path.ends_with(".rs") {
        if line.starts_with("//") {
            return false;
        }
        static EXEC: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?:["' /]|^)(?:python|pypy|pip)[\d.]*(?:\.exe)?(?:["' ]|$)|\b(?:pyo3|cpython|libpython|rustpython)\b"#).unwrap()
        });
        if !EXEC.is_match(line) {
            return false;
        }
        return !matches!(
            (path, line),
            (
                "rust/crates/pm-host/src/main.rs",
                r#".header("x-upstream", "python")"#
                    | r#"Some("python")"#
                    | r#"assert_eq!(headers["x-upstream"], "python");"#
            ) | (
                "rust/tools/pm-tools/src/bin/check-compat-matrix.rs",
                r#".unwrap_or_else(|| if cfg!(windows) { "python" } else { "python3" }.into()),"#
            ) | (
                "rust/tools/pm-tools/src/bin/check-summary-compat.rs"
                    | "rust/tools/pm-tools/src/build_worker/imports.rs",
                r#"let python = std::env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());"#
                    | r#"let python = env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());"#
            ) | (
                "rust/tools/pm-tools/src/exploration_drill.rs",
                r#"let python = env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());"#
            ) | (
                "rust/tools/pm-tools/src/bin/check-verifier-image.rs",
                r##"r#"ENTRYPOINT ["python3", "-I", "/opt/proofmesh/worker.pyz"]"#,"##
                    | r#""python3 -I /opt/proofmesh/worker.pyz --version","#
            )
        );
    }
    if line.starts_with('#') && !line.starts_with("#!") {
        return false;
    }
    // Only these three removal and absence checks may refer to Python.
    if path == "deploy/Dockerfile.worker-rust"
        && matches!(
            line,
            r#"find /usr/share/gcc/python/libstdcxx /usr/share/gdb/auto-load -type f -name '*.py' -delete; \"#
                | r#"test ! -x /usr/bin/python3 && test ! -x /usr/bin/python; \"#
                | r#"test -z "$(find /usr /opt -type f \( -name '*.py' -o -name '*.pyc' -o -name 'python3*' -o -name python \) -print -quit)"; \"#
        )
    {
        return false;
    }
    PY.is_match(line)
}

#[test]
fn engine_runtime_stays_native() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let mut errors = vec![];
    for path in files().split_terminator('\0').filter(|p| runtime_file(p)) {
        let source = fs::read_to_string(root.join(path)).unwrap();
        for (n, line) in source.lines().enumerate() {
            if forbidden(path, line) {
                errors.push(format!("{path}:{}", n + 1));
            }
        }
    }
    assert!(errors.is_empty(), "Python runtime references: {errors:?}");
}

#[test]
fn catches_runtime_regressions() {
    for (path, line) in [
        (
            "rust/crates/pm-host/src/main.rs",
            r#"Command::new("/usr/bin/python3")"#,
        ),
        (
            "rust/crates/pm-worker/build.rs",
            r#"Command::new("python")"#,
        ),
        (
            "rust/tools/pm-tools/src/bin/check-summary-compat.rs",
            r#"cmd.arg("python3");"#,
        ),
        (
            "rust/tools/pm-sqlite-import/Cargo.toml",
            r#"bridge = { package = "pyo3" }"#,
        ),
        (
            "deploy/pm-host.service.example",
            "ExecStartPre=/usr/bin/python3",
        ),
        ("Dockerfile", "RUN apt install python3"),
        ("deploy/Dockerfile.worker-rust", "COPY worker.pyz /opt/"),
    ] {
        assert!(runtime_file(path) && forbidden(path, line), "{path}");
    }
}
