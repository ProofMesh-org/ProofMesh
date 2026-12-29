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
    let (code, stdout, stderr) = run_native(cwd, &["--self-test"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout,
        "check_rust_layers.py --self-test: OK (3 positive + 10 negative boundary checks passed)\n"
    );
    assert_eq!(stderr, "");
}

fn run_native(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_check-rust-layers"))
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n"),
        String::from_utf8(out.stderr).unwrap().replace("\r\n", "\n"),
    )
}

const APPROVED_MEMBERS: &str = concat!(
    "[members]\n",
    "\"crates/pm-domain\" = 1\n",
    "\"crates/pm-data\" = 1\n",
    "\"crates/pm-service\" = 1\n",
    "\"crates/pm-router\" = 1\n",
    "\"crates/pm-host\" = 1\n",
);

fn architecture_fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    fs::create_dir(&root).unwrap();
    let members = [
        "crates/pm-domain",
        "crates/pm-data",
        "crates/pm-service",
        "crates/pm-router",
        "crates/pm-host",
    ];
    let members_toml = members
        .iter()
        .map(|m| format!("\"{m}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        root.join("Cargo.toml"),
        format!("[workspace]\nmembers = [{members_toml}]\n"),
    )
    .unwrap();
    for m in members {
        let dir = root.join(m);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"), "[dependencies]\n").unwrap();
        fs::write(dir.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    }

    tmp
}

#[test]
fn architecture_gate_enforces_policy_and_topics() {
    let tmp = architecture_fixture();
    let root = tmp.path().join("ws");
    // Missing architecture.toml must fail closed when concrete members are declared.
    let (code, _, stderr) = run_native(tmp.path(), &["--rust-root", "ws"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("missing architecture policy"), "{stderr}");
    assert!(stderr.contains("unapproved workspace member"), "{stderr}");

    // Valid architecture.toml approving all members passes.
    fs::write(root.join("architecture.toml"), APPROVED_MEMBERS).unwrap();
    let (code, _, stderr) = run_native(tmp.path(), &["--rust-root", "ws"]);
    assert_eq!(code, 0, "{stderr}");

    // Comments mentioning research terms must not false-positive.
    let clean = concat!(
        "// Vaughan parity\n",
        "/* Liouville Goldbach_Barrier */\n",
        "pub const QUOTE: char = '\"';\n",
        "pub fn clean() {}\n",
    );
    fs::write(root.join("crates/pm-service/src/lib.rs"), clean).unwrap();
    let (code, _, stderr) = run_native(tmp.path(), &["--rust-root", "ws"]);
    assert_eq!(code, 0, "{stderr}");

    // Case-insensitive topic gate catches uppercase variants on every alternation branch,
    // including inside URL string literals containing `//`.
    for sample in [
        "pub fn run_Vaughan() {}\n",
        "pub fn check_Liouville() {}\n",
        "pub const X: &str = \"https://example.com/Goldbach_Barrier\";\n",
        "pub const G: &str = \"goldbach\";\n",
        "pub const GRH_U: &str = \"grh_support\";\n",
        "pub const GRH_D: &str = \"GRH-mode\";\n",
        "pub const R: &str = \"RiemannHypothesis\";\n",
        "pub const TB_U: &str = \"task_breaker\";\n",
        "pub const TB_D: &str = \"task-breaker\";\n",
        "pub const RC_U: &str = \"reflux_congestion\";\n",
        "pub const RC_D: &str = \"reflux-congestion\";\n",
        "pub const CP: &str = \"catalogue-paused\";\n",
        "pub const Y: &str = \"PM_SUCCESS_MINER\";\n",
    ] {
        fs::write(root.join("crates/pm-service/src/lib.rs"), sample).unwrap();
        let (code, _, stderr) = run_native(tmp.path(), &["--rust-root", "ws"]);
        assert_eq!(code, 1, "expected topic block for: {sample}");
        assert!(
            stderr.contains("research logic belongs in an external lab"),
            "{stderr}"
        );
    }
    // Generic Lean module import `ResearchSupport.GRH` has no separator after `GRH` and stays allowed.
    fs::write(
        root.join("crates/pm-service/src/lib.rs"),
        "pub const MOD: &str = \"ResearchSupport.GRH\";\n",
    )
    .unwrap();
    let (code, _, stderr) = run_native(tmp.path(), &["--rust-root", "ws"]);
    assert_eq!(
        code, 0,
        "ResearchSupport.GRH must not trigger topic gate: {stderr}"
    );
}

#[test]
fn legacy_protocol_tokens_may_repeat_but_do_not_allow_new_topics() {
    let tmp = architecture_fixture();
    let root = tmp.path().join("ws");
    let policy = format!(
        "{APPROVED_MEMBERS}\
        [topic]\n\"crates/pm-service/src/catalog.rs\" = [\"GOLDBACH_PROVED\"]\n"
    );
    fs::write(root.join("architecture.toml"), policy).unwrap();

    let run = || run_native(tmp.path(), &["--rust-root", "ws"]);
    let path = "crates/pm-service/src/catalog.rs";
    let other = "crates/pm-service/src/new_catalog.rs";
    // Include raw strings and nested comments so only the live metadata counts.
    let catalog = "/* parity /* parity */ parity */\nconst LABEL: &str = r#\"GOLDBACH_PROVED\"#;\n";
    fs::write(root.join(path), catalog.repeat(2)).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 0, "{err}");

    fs::write(
        root.join(path),
        "const EXTRA: &str = \"GOLDBACH_PROVED_EXTRA\";",
    )
    .unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 1);
    assert!(
        err.contains(path) && err.contains("research logic belongs in an external lab"),
        "{err}"
    );

    fs::write(root.join(path), catalog).unwrap();
    fs::write(root.join(other), catalog).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 1);
    assert!(
        err.contains(other) && err.contains("research logic belongs in an external lab"),
        "{err}"
    );
}

#[test]
fn architecture_rejects_unapproved_members_and_topic_packages_behind_aliases() {
    let tmp = architecture_fixture();
    let root = tmp.path().join("ws");
    let run = || run_native(tmp.path(), &["--rust-root", "ws"]);
    // A catalog entry cannot turn a research crate into a platform component.
    fs::write(
        root.join("architecture.toml"),
        format!("{APPROVED_MEMBERS}\"crates/pm-parity\" = 1\n"),
    )
    .unwrap();
    let workspace = root.join("Cargo.toml");
    let original = fs::read_to_string(&workspace).unwrap();
    for member in ["crates/pm-extra", "crates/pm-parity"] {
        let members = original.replace("members = [", &format!("members = [\"{member}\", "));
        fs::write(&workspace, members).unwrap();
        let (exit, _, err) = run();
        assert_eq!(exit, 1, "{err}");
        assert!(
            err.contains(&format!("unapproved workspace member {member}")),
            "{err}"
        );
    }
    fs::write(&workspace, original).unwrap();

    let manifest = root.join("crates/pm-domain/Cargo.toml");
    let alias = "helper = { package = 'pm-barrier-ledger', version = '1' }";
    for section in [
        "dev-dependencies",
        "dependencies",
        "target.'cfg(unix)'.build-dependencies",
    ] {
        fs::write(&manifest, format!("[{section}]\n{alias}\n")).unwrap();
        let (exit, _, err) = run();
        if section == "dev-dependencies" {
            assert_eq!(exit, 0, "{err}");
        } else {
            assert_eq!(exit, 1, "{section}: {err}");
            assert!(
                err.contains("research dependency pm-barrier-ledger"),
                "{err}"
            );
        }
    }
}

#[test]
fn service_concrete_types_and_host_grouped_data_modules_are_blocked() {
    let tmp = architecture_fixture();
    let root = tmp.path().join("ws");
    fs::write(root.join("architecture.toml"), APPROVED_MEMBERS).unwrap();
    let run = || run_native(tmp.path(), &["--rust-root", "ws"]);

    // pm-service forbids concrete PG handles/repos in production code, not #[cfg(test)].
    let service = root.join("crates/pm-service/src/lib.rs");
    fs::write(&service, "use pm_data::PgPoolHandle;\n").unwrap();
    let (code, _, err) = run();
    assert_eq!(code, 1);
    assert!(
        err.contains("forbidden concrete pm-data type 'PgPoolHandle'"),
        "{err}"
    );
    fs::write(
        &service,
        "#[cfg(test)]\nmod tests { use pm_data::PgRepositories; }\npub fn ok() {}\n",
    )
    .unwrap();
    assert_eq!(run().0, 0);

    // pm-host blocks direct, single-line grouped, and multiline grouped business-module imports.
    let host = root.join("crates/pm-host/src/lib.rs");
    for sample in [
        "use pm_data::event_outbox::Replay;\n",
        "use pm_data::{event_outbox::Delivery, DataError, PgPoolHandle};\n",
        "use pm_data::{\n    event_outbox::{Replay, ReplayRange},\n    PgPoolHandle,\n};\n",
        "use pm_data::{\n    PgPoolHandle,\n    task_breaker::Config,\n};\n",
    ] {
        fs::write(&host, sample).unwrap();
        let (code, _, err) = run();
        assert_eq!(code, 1, "expected block for: {sample}");
        assert!(err.contains("forbidden pm-data business module"), "{err}");
    }

    // Composition-root wiring + unrelated local identifiers after `;` must not false-positive.
    fs::write(
        &host,
        "use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};\nconst event_outbox: usize = 1;\npub fn ok() {}\n",
    )
    .unwrap();
    let (code, _, err) = run();
    assert_eq!(code, 0, "{err}");
}

#[test]
fn architecture_exempts_suffix_and_subdir_test_modules() {
    let tmp = architecture_fixture();
    let root = tmp.path().join("ws");
    fs::write(root.join("architecture.toml"), APPROVED_MEMBERS).unwrap();
    let run = || run_native(tmp.path(), &["--rust-root", "ws"]);

    let fixture = "pub const LABEL: &str = \"Vaughan\";";
    let suffix = root.join("crates/pm-service/src/presence_tests.rs");
    let subdir = root.join("crates/pm-service/src/presence_tests/fixtures.rs");
    fs::create_dir_all(subdir.parent().unwrap()).unwrap();
    fs::write(&suffix, fixture).unwrap();
    fs::write(&subdir, fixture).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 0, "expected *_tests.rs and *_tests/ exemption: {err}");

    // Non-test file containing `_tests_` in the stem must still be enforced.
    let helper = root.join("crates/pm-service/src/presence_tests_helper.rs");
    fs::write(&helper, fixture).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 1);
    assert!(
        err.contains("presence_tests_helper.rs: research logic belongs in an external lab"),
        "{err}"
    );
}

#[test]
fn architecture_isolates_topic_scan_from_inline_cfg_test() {
    let tmp = architecture_fixture();
    let root = tmp.path().join("ws");
    fs::write(root.join("architecture.toml"), APPROVED_MEMBERS).unwrap();
    let run = || run_native(tmp.path(), &["--rust-root", "ws"]);
    let target = root.join("crates/pm-service/src/lib.rs");

    // Retired research terms inside inline #[cfg(test)] regression tests must not false-positive.
    let regression_only = concat!(
        "pub fn ok() {}\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    const BRACE: &str = \"}} Vaughan\";\n",
        "    const BARRIER: &str = \"goldbach_barrier\";\n",
        "    const MINER: &str = \"pm_success_miner\";\n",
        "}\n",
    );
    fs::write(&target, regression_only).unwrap();
    let (exit, _, err) = run();
    assert_eq!(
        exit, 0,
        "inline #[cfg(test)] topic mention should pass: {err}"
    );

    // Topic mentions in production code after #[cfg(test)] must still be blocked.
    let leaked_prod = concat!(
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    const OK: &str = \"Vaughan\";\n",
        "}\n",
        "pub const LEAK: &str = \"Liouville\";\n",
    );
    fs::write(&target, leaked_prod).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 1);
    assert!(
        err.contains("research logic belongs in an external lab"),
        "{err}"
    );

    // Putting #[cfg(test)] inside a production string literal must not bypass the topic gate.
    let smuggled =
        "pub const S: &str = \"#[cfg(test)] mod t { const X: &str = \\\"Vaughan\\\"; }\";\n";
    fs::write(&target, smuggled).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 1);
    assert!(
        err.contains("research logic belongs in an external lab"),
        "{err}"
    );
    fs::write(&target, "pub fn ok() {}\n").unwrap();

    // Dedicated test modules (`*_tests.rs`, `*_tests/`, `/tests/`, `/tests.rs`) are exempt
    // from the topic scan just like inline `#[cfg(test)]` blocks.
    let test_payload = concat!(
        "const G: &str = \"goldbach\";\n",
        "const R: &str = \"riemann\";\n",
        "const T: &str = \"task_breaker reflux-congestion catalogue-paused grh_support\";\n",
    );
    let test_paths = [
        "crates/pm-service/src/retired_tests.rs",
        "crates/pm-service/src/retired_tests/goldbach_compat.rs",
        "crates/pm-router/src/tests/route_matrix.rs",
        "crates/pm-host/src/tests.rs",
    ];
    for rel in test_paths {
        let full = root.join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, test_payload).unwrap();
    }
    let (exit, _, err) = run();
    assert_eq!(
        exit, 0,
        "test modules must be exempt from topic scan: {err}"
    );
}
