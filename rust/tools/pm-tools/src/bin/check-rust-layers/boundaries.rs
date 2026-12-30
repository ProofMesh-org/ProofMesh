use super::architecture::{architecture, production_deps};
use super::source::scan_source;
use regex::Regex;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use toml::Table;

pub(super) const REQUIRED: &[&str] =
    &["pm-domain", "pm-data", "pm-service", "pm-router", "pm-host"];
const BOUNDARIES: &[(&str, &[&str])] = &[
    (
        "pm-domain",
        &[
            "pm-data",
            "pm-service",
            "pm-router",
            "pm-host",
            "axum",
            "tower",
            "http",
            "sqlx",
            "tokio-postgres",
            "deadpool-postgres",
            "reqwest",
        ],
    ),
    (
        "pm-data",
        &[
            "pm-service",
            "pm-router",
            "pm-host",
            "axum",
            "tower",
            "http",
        ],
    ),
    (
        "pm-service",
        &[
            "pm-router",
            "pm-host",
            "axum",
            "tower",
            "http",
            "sqlx",
            "tokio-postgres",
            "deadpool-postgres",
        ],
    ),
    (
        "pm-router",
        &[
            "pm-data",
            "pm-host",
            "sqlx",
            "tokio-postgres",
            "deadpool-postgres",
            "reqwest",
        ],
    ),
    (
        "pm-bench",
        &[
            "pm-domain",
            "pm-data",
            "pm-service",
            "pm-router",
            "pm-host",
            "axum",
            "tower",
            "sqlx",
            "tokio-postgres",
            "deadpool-postgres",
        ],
    ),
];

fn source_files(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            source_files(&path, files)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") && path.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

fn import_patterns(forbidden: &[&str]) -> Vec<(String, Regex)> {
    let names: BTreeSet<_> = forbidden
        .iter()
        .map(|name| name.replace('-', "_"))
        .collect();
    names
        .into_iter()
        .map(|name| {
            let expr = format!(r"(?:^|[^A-Za-z0-9_])(?:use\s+{name}\b|{name}::)");
            (name, Regex::new(&expr).expect("valid boundary pattern"))
        })
        .collect()
}

const FORBIDDEN_SERVICE_TYPES: &[&str] = &["PgRepositories", "PgPoolHandle", "PgPoolConfig"];
const FORBIDDEN_HOST_DATA_MODULES: &[&str] = &[
    "reflux_congestion",
    "task_breaker",
    "event_outbox",
    "summary_changes",
];

fn word_patterns(idents: &[&str]) -> Vec<(String, Regex)> {
    idents
        .iter()
        .map(|ident| {
            let expr = format!(r"\b{ident}\b");
            (
                (*ident).to_owned(),
                Regex::new(&expr).expect("valid ident pattern"),
            )
        })
        .collect()
}

fn host_data_module_patterns(modules: &[&str]) -> Vec<(String, Regex)> {
    modules
        .iter()
        .map(|module| {
            let expr = format!(r"(?:^|[^A-Za-z0-9_])pm_data\s*::(?:\s*\{{[^;]*\b|\s*){module}\b");
            (
                format!("pm_data::{module}"),
                Regex::new(&expr).expect("valid host data module pattern"),
            )
        })
        .collect()
}

fn sorted_source_files(src: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    source_files(src, &mut files).map_err(|e| format!("{}: {e}", src.display()))?;
    // pathlib orders Windows paths by case-insensitive components.
    #[cfg(windows)]
    files.sort_by_cached_key(|p| {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
    });
    #[cfg(not(windows))]
    files.sort();
    Ok(files)
}

pub(super) fn check(root: &Path) -> Result<Vec<String>, String> {
    let manifest = root.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(vec![format!(
            "missing workspace Cargo.toml at {}",
            manifest.display()
        )]);
    }
    let crates = root.join("crates");
    let mut errors = Vec::new();
    for name in REQUIRED {
        if !crates.join(name).join("Cargo.toml").is_file() {
            errors.push(format!("missing required crate: {name}"));
        }
    }
    for &(name, forbidden) in BOUNDARIES {
        let dir = crates.join(name);
        let manifest = dir.join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text =
            fs::read_to_string(&manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
        let table: Table =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", manifest.display()))?;
        for dep in production_deps(&table) {
            if forbidden.contains(&dep) {
                errors.push(format!("{name}/Cargo.toml forbids dependency '{dep}'"));
            }
        }
        let src = dir.join("src");
        if src.is_dir() {
            let patterns = import_patterns(forbidden);
            for file in sorted_source_files(&src)? {
                let text =
                    fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
                let path = file.strip_prefix(root).unwrap().display();
                for ident in scan_source(&text, &patterns) {
                    errors.push(format!("{path} references forbidden crate '{ident}'"));
                }
            }
        }
    }
    let service_src = crates.join("pm-service").join("src");
    if service_src.is_dir() {
        let patterns = word_patterns(FORBIDDEN_SERVICE_TYPES);
        for file in sorted_source_files(&service_src)? {
            let path_str = file
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if path_str.contains("/tests/")
                || path_str.ends_with("/tests.rs")
                || path_str.ends_with("_tests.rs")
            {
                continue;
            }
            let text = fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            for ident in scan_source(&text, &patterns) {
                errors.push(format!(
                    "{path_str} references forbidden concrete pm-data type '{ident}'"
                ));
            }
        }
    }
    let host_src = crates.join("pm-host").join("src");
    if host_src.is_dir() {
        let patterns = host_data_module_patterns(FORBIDDEN_HOST_DATA_MODULES);
        for file in sorted_source_files(&host_src)? {
            let path_str = file
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if path_str.contains("/tests/")
                || path_str.ends_with("/tests.rs")
                || path_str.ends_with("_tests.rs")
            {
                continue;
            }
            let text = fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            for ident in scan_source(&text, &patterns) {
                errors.push(format!(
                    "{path_str} calls forbidden pm-data business module '{ident}' (route via pm-service)"
                ));
            }
        }
    }
    architecture(root, &mut errors)?;
    Ok(errors)
}
