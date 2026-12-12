//! Native stdout/stderr/exit contract. Set PM_LAYER_REFERENCE_PYTHON to compare the old CLI too.
use std::{env, fs, path::Path, process::Command};

fn assert_run(root: &Path, args: &[&str], status: i32, stdout: &str, stderr: &str) {
    let mut commands = vec![Command::new(env!("CARGO_BIN_EXE_check-rust-layers"))];
    if let Some(python) = env::var_os("PM_LAYER_REFERENCE_PYTHON") {
        let reference = env::var_os("PM_REFERENCE_ROOT")
            .expect("set PM_REFERENCE_ROOT to the historical checkout");
        let mut old = Command::new(python);
        old.arg(
            Path::new(&reference)
                .canonicalize()
                .unwrap()
                .join("scripts/check_rust_layers.py"),
        );
        commands.push(old);
    }
    for mut cmd in commands {
        let out = cmd.current_dir(root).args(args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(status),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = |bytes| String::from_utf8(bytes).unwrap().replace("\r\n", "\n");
        assert_eq!(text(out.stdout), stdout, "{cmd:?}");
        assert_eq!(text(out.stderr), stderr, "{cmd:?}");
    }
}

#[test]
fn layer_gate_cli_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();
    let root = cwd.join("fixture workspace");
    let args = ["--rust-root", "fixture workspace"];
    assert_run(
        cwd,
        &args,
        1,
        "",
        &format!(
            "Rust layer boundary violations detected:\n  - missing workspace Cargo.toml at {}\n",
            Path::new("fixture workspace").join("Cargo.toml").display()
        ),
    );
    fs::create_dir(&root).unwrap();
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    for name in [
        "pm-domain",
        "pm-data",
        "pm-service",
        "pm-router",
        "pm-host",
        "pm-bench",
    ] {
        let dir = root.join("crates").join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"), "[dev-dependencies]\nsqlx = '1'\n[target.'cfg(windows)'.dev-dependencies]\nreqwest = '1'\n").unwrap();
        fs::write(dir.join("src/lib.rs"), "/* multi\nuse sqlx; */ // use reqwest;\nuse my_sqlx::Client;\n#[cfg(test)]\nuse axum::Fake;\n").unwrap();
    }
    assert_run(
        cwd,
        &args,
        0,
        "Rust 3-layer boundary check OK (fixture workspace)\n",
        "",
    );
    let crates = root.join("crates");
    fs::remove_file(crates.join("pm-host/Cargo.toml")).unwrap();
    fs::write(crates.join("pm-router/Cargo.toml"), "[dependencies]\napi = { package = 'pm-data', version = '1' }\n[target.'cfg(windows)'.build-dependencies]\nweb = { package = 'reqwest', version = '1' }\n").unwrap();
    fs::write(
        crates.join("pm-bench/Cargo.toml"),
        "[build-dependencies]\npm-host.workspace = true\n",
    )
    .unwrap();
    fs::write(
        crates.join("pm-service/src/lib.rs"),
        "use\naxum as lib;\nfn load() { sqlx::query(); }\n",
    )
    .unwrap();
    let source = Path::new("crates")
        .join("pm-service")
        .join("src")
        .join("lib.rs");
    let errors = format!("Rust layer boundary violations detected:\n  - missing required crate: pm-host\n  - {0} references forbidden crate 'axum'\n  - {0} references forbidden crate 'sqlx'\n  - pm-router/Cargo.toml forbids dependency 'pm-data'\n  - pm-router/Cargo.toml forbids dependency 'reqwest'\n  - pm-bench/Cargo.toml forbids dependency 'pm-host'\n", source.display());
    assert_run(cwd, &args, 1, "", &errors);
    assert_run(
        cwd,
        &["--self-test"],
        0,
        "check_rust_layers.py --self-test: OK (1 positive + 7 negative boundary checks passed)\n",
        "",
    );
}
