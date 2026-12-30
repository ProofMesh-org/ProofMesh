use super::boundaries::{check, REQUIRED};
use std::fs;
use std::path::Path;

pub(super) fn self_test() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\n",
    )?;
    for layer in REQUIRED {
        let dir = root.join("crates").join(layer);
        fs::create_dir_all(dir.join("src"))?;
        fs::write(dir.join("Cargo.toml"), "[dependencies]\n")?;
    }
    if !check(root)?.is_empty() {
        return Err("clean workspace failed".into());
    }
    for (layer, dep) in [
        ("pm-router", "pm-data"),
        ("pm-router", "reqwest"),
        ("pm-service", "axum"),
        ("pm-service", "sqlx"),
        ("pm-data", "axum"),
        ("pm-domain", "reqwest"),
    ] {
        let path = root.join("crates").join(layer).join("Cargo.toml");
        fs::write(&path, format!("[dependencies]\n{dep} = '1'\n"))?;
        if check(root)? != [format!("{layer}/Cargo.toml forbids dependency '{dep}'")] {
            return Err(format!("unexpected diagnostics for {layer} dependency {dep}").into());
        }
        fs::write(path, "[dependencies]\n")?;
    }
    let source = Path::new("crates/pm-router/src/lib.rs");
    fs::write(
        root.join(source),
        "#[cfg(test)]\nmod tests { use pm_data::UnwiredRepository; }\n/* nested /* #[cfg(test)] */ */\nconst URL: &str = \"https://example.com\";\nuse pm_data::UnwiredRepository;\n",
    )?;
    if !check(root)?
        .iter()
        .any(|e| e.ends_with("references forbidden crate 'pm_data'"))
    {
        return Err("missed pm-router source violation after #[cfg(test)] block".into());
    }
    fs::write(
        root.join(source),
        "#[cfg(test)]\nmod tests { use pm_data::UnwiredRepository; }\nconst HINT: &str = \"use pm_data::Foo\";\n",
    )?;
    if !check(root)?.is_empty() {
        return Err("false positive in #[cfg(test)] block or string literal".into());
    }
    fs::write(
        root.join(source),
        "const QUOTES: [char; 2] = ['\\'', '\"'];\nuse pm_data::UnwiredRepository;\n",
    )?;
    if check(root)?.is_empty() {
        return Err("escaped single-quote char literal hid forbidden import".into());
    }
    fs::write(root.join(source), "pub fn ok() {}\n")?;
    // C-055 / DEC-35 Option A: pm-service forbids concrete PG handles/repositories in prod code.
    let service_src = root.join("crates/pm-service/src/lib.rs");
    fs::write(&service_src, "use pm_data::PgRepositories;\n")?;
    if !check(root)?
        .iter()
        .any(|e| e.contains("forbidden concrete pm-data type 'PgRepositories'"))
    {
        return Err("missed concrete PgRepositories violation in pm-service".into());
    }
    fs::write(
        &service_src,
        "#[cfg(test)]\nmod tests { use pm_data::PgRepositories; }\nconst DOC: &str = \"PgPoolHandle\";\n",
    )?;
    if !check(root)?.is_empty() {
        return Err("false positive for PgRepositories in pm-service #[cfg(test)]".into());
    }
    // C-055 / X02 SEAM-07: pm-host forbids direct business-module calls into pm-data
    // (including single-line and multiline grouped `pm_data::{ ... }` imports), while
    // permitting composition-root PgPoolConfig/PgPoolHandle/PgRepositories wiring.
    let host_src = root.join("crates/pm-host/src/lib.rs");
    fs::write(&host_src, "use pm_data::event_outbox::Replay;\n")?;
    if !check(root)?
        .iter()
        .any(|e| e.contains("forbidden pm-data business module 'pm_data::event_outbox'"))
    {
        return Err("missed pm-host direct pm_data::event_outbox violation".into());
    }
    fs::write(
        &host_src,
        "use pm_data::{\n    event_outbox::{Replay, ReplayRange},\n    PgPoolHandle,\n};\n",
    )?;
    if !check(root)?
        .iter()
        .any(|e| e.contains("forbidden pm-data business module 'pm_data::event_outbox'"))
    {
        return Err(
            "missed pm-host multiline grouped pm_data::{event_outbox::...} violation".into(),
        );
    }
    fs::write(
        &host_src,
        "use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};\nconst event_outbox: usize = 1;\n#[cfg(test)]\nmod t { use pm_data::task_breaker::Config; }\n",
    )?;
    if !check(root)?.is_empty() {
        return Err("false positive for composition-root pm-data wiring in pm-host".into());
    }
    println!(
        "check_rust_layers.py --self-test: OK (3 positive + 10 negative boundary checks passed)"
    );
    Ok(())
}
