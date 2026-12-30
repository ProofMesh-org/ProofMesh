//! Native Rust Engine runtime boundary across tracked source and deployment files.
use regex::Regex;
use std::{fs, path::Path, process::Command, sync::LazyLock};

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

const CRATES: &[&str] = &["rust/crates/pm-host/", "rust/tools/pm-tools/"];

fn runtime_file(path: &str) -> bool {
    if path.contains("/tests/") || path.ends_with("/tests.rs") {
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

// Rust runtime sources and Dockerfiles have zero Python exceptions.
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
        return EXEC.is_match(line);
    }
    if line.starts_with('#') && !line.starts_with("#!") {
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
        ("rust/crates/pm-host/build.rs", r#"Command::new("python")"#),
        (
            "rust/tools/pm-tools/src/bin/check-verifier-image.rs",
            r#"cmd.arg("python3");"#,
        ),
        (
            "rust/tools/pm-tools/Cargo.toml",
            r#"bridge = { package = "pyo3" }"#,
        ),
        (
            "deploy/pm-host.service.example",
            "ExecStartPre=/usr/bin/python3",
        ),
        ("Dockerfile", "RUN apt install python3"),
        ("deploy/Dockerfile.verifier", "COPY worker.pyz /opt/"),
    ] {
        assert!(runtime_file(path) && forbidden(path, line), "{path}");
    }
}
