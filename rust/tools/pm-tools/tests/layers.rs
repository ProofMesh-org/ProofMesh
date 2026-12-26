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
fn architecture_gate_enforces_budgets_and_topics() {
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
    fs::write(
        root.join("crates/pm-service/src/lib.rs"),
        "pub fn ok() {}\n",
    )
    .unwrap();

    // Oversized production file (> 1000 lines) is blocked.
    let big = "pub fn a() {}\n".repeat(1001);
    fs::write(root.join("crates/pm-host/src/big.rs"), big).unwrap();
    let (code, _, stderr) = run_native(tmp.path(), &["--rust-root", "ws"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("exceeds 1000 (#880)"), "{stderr}");
    fs::remove_file(root.join("crates/pm-host/src/big.rs")).unwrap();

    // New unapproved mock repository file is blocked.
    fs::create_dir_all(root.join("crates/pm-data/src/mock")).unwrap();
    fs::write(
        root.join("crates/pm-data/src/mock/new.rs"),
        "pub struct M;\n",
    )
    .unwrap();
    let (code, _, stderr) = run_native(tmp.path(), &["--rust-root", "ws"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("new or expanded mock repository"),
        "{stderr}"
    );
}

#[test]
fn architecture_exceptions_are_per_file_and_stop_at_the_declared_count() {
    let tmp = architecture_fixture();
    let root = tmp.path().join("ws");
    let policy = format!(
        "{APPROVED_MEMBERS}\
        [lines]\n\"tools/helper/src/legacy.rs\" = 1002\n\
        [mock]\n\"crates/pm-data/src/mock.rs\" = 2\n\
        [topic]\n\"crates/pm-service/src/catalog.rs\" = 1\n"
    );
    fs::write(root.join("architecture.toml"), policy).unwrap();
    fs::create_dir_all(root.join("tools/helper/src")).unwrap();

    // Include raw strings and nested comments so only the live metadata counts.
    let catalog = "/* parity /* parity */ parity */\nconst LABEL: &str = r#\"a//Vaughan\"#;\n";
    for (path, other, exact, extra, diagnostic) in [
        (
            "tools/helper/src/legacy.rs",
            "tools/helper/src/other.rs",
            "// line\n".repeat(1002),
            "// one more",
            "lines exceeds",
        ),
        (
            "crates/pm-data/src/mock.rs",
            "crates/pm-data/src/other/mock.rs",
            "struct Legacy;\n// retained\n".to_owned(),
            "struct Added;",
            "new or expanded mock repository",
        ),
        (
            "crates/pm-service/src/catalog.rs",
            "crates/pm-service/src/new_catalog.rs",
            catalog.to_owned(),
            "const EXTRA: &str = \"Liouville\";",
            "research logic belongs in an external lab",
        ),
    ] {
        let run = || run_native(tmp.path(), &["--rust-root", "ws"]);
        fs::write(root.join(path), &exact).unwrap();
        let (exit, _, err) = run();
        assert_eq!(exit, 0, "{path}: {err}");

        fs::write(root.join(path), format!("{exact}{extra}")).unwrap();
        let (exit, _, err) = run();
        assert_eq!(exit, 1, "{path}: {err}");
        assert!(err.contains(path) && err.contains(diagnostic), "{err}");

        fs::create_dir_all(root.join(other).parent().unwrap()).unwrap();
        fs::write(root.join(path), &exact).unwrap();
        fs::write(root.join(other), &exact).unwrap();
        let (exit, _, err) = run();
        assert_eq!(exit, 1, "{other}: {err}");
        assert!(err.contains(other) && err.contains(diagnostic), "{err}");
        fs::remove_file(root.join(other)).unwrap();
    }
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

    let large = "fn case() {}\n".repeat(1200);
    let suffix = root.join("crates/pm-service/src/presence_tests.rs");
    let subdir = root.join("crates/pm-service/src/presence_tests/fixtures.rs");
    fs::create_dir_all(subdir.parent().unwrap()).unwrap();
    fs::write(&suffix, &large).unwrap();
    fs::write(&subdir, &large).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 0, "expected *_tests.rs and *_tests/ exemption: {err}");

    // Non-test file containing `_tests_` in the stem must still be enforced.
    let helper = root.join("crates/pm-service/src/presence_tests_helper.rs");
    fs::write(&helper, "pub fn prod() {}\n".repeat(1001)).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 1);
    assert!(
        err.contains("presence_tests_helper.rs: 1001 lines exceeds 1000 (#880)"),
        "{err}"
    );
}

#[test]
fn architecture_counts_production_lines_excluding_inline_cfg_test() {
    let tmp = architecture_fixture();
    let root = tmp.path().join("ws");
    fs::write(root.join("architecture.toml"), APPROVED_MEMBERS).unwrap();
    let run = || run_native(tmp.path(), &["--rust-root", "ws"]);
    let target = root.join("crates/pm-service/src/presence.rs");

    // 200 production lines + >1000 lines inside #[cfg(test)] and #[cfg(all(test, ...))],
    // including unbalanced braces inside string, raw-string, char, and comment literals.
    let prod_with_large_tests = format!(
        "{}\n\
        #[cfg(test)]\n\
        // doc comment; with semicolon\n\
        #[allow(dead_code)]\n\
        mod tests {{\n\
            const STR_BRACE: &str = \"}}}}}}\";\n\
            const RAW_BRACE: &str = r#\"}}}}\"#;\n\
            const CHAR_BRACE: char = '}}';\n\
            // unbalanced }} in comment\n\
        {}}}\n\
        #[cfg(all(test, target_os = \"linux\"))]\n\
        mod linux_tests {{\n\
        {}}}\n",
        "pub fn prod() {}\n".repeat(200),
        "    fn t() {}\n".repeat(950),
        "    fn u() {}\n".repeat(200),
    );
    fs::write(&target, prod_with_large_tests).unwrap();
    let (exit, _, err) = run();
    assert_eq!(
        exit, 0,
        "inline #[cfg(test)] should not count toward prod lines: {err}"
    );

    // Exactly 1000 production lines plus a trailing #[cfg(test)] block must pass cleanly.
    let exact_boundary = format!(
        "{}#[cfg(test)]\nmod tests {{\n    fn t() {{}}\n}}\n",
        "pub fn prod() {}\n".repeat(1000),
    );
    fs::write(&target, exact_boundary).unwrap();
    let (exit, _, err) = run();
    assert_eq!(
        exit, 0,
        "exact 1000 prod lines + #[cfg(test)] should pass: {err}"
    );

    // >1000 production lines must still be rejected even with #[cfg(test)] present.
    let oversized_prod = format!(
        "{}#[cfg(test)]\nmod tests {{\n    fn t() {{}}\n}}\n",
        "pub fn prod() {}\n".repeat(1001),
    );
    fs::write(&target, oversized_prod).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 1);
    assert!(
        err.contains("presence.rs: 1001 lines exceeds 1000 (#880)"),
        "{err}"
    );

    // A comment or string literal mentioning #[cfg(test)] must not hide subsequent prod lines.
    let spoofed = format!(
        "// #[cfg(test)]\npub const S: &str = \"#[cfg(test)]\";\n{}",
        "pub fn prod() {}\n".repeat(1000),
    );
    fs::write(&target, spoofed).unwrap();
    let (exit, _, err) = run();
    assert_eq!(exit, 1);
    assert!(err.contains("lines exceeds 1000 (#880)"), "{err}");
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
