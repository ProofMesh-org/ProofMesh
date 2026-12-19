//! Enforce production dependency and source boundaries without building the target workspace.
use regex::Regex;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;
use toml::Table;

const REQUIRED: &[&str] = &["pm-domain", "pm-data", "pm-service", "pm-router", "pm-host"];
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

fn production_deps(manifest: &Table) -> BTreeSet<&str> {
    let mut deps = BTreeSet::new();
    let targets = manifest
        .get("target")
        .and_then(|v| v.as_table())
        .into_iter()
        .flat_map(|t| t.values())
        .filter_map(|v| v.as_table());
    for table in std::iter::once(manifest).chain(targets) {
        for section in ["dependencies", "build-dependencies"] {
            if let Some(entries) = table.get(section).and_then(|v| v.as_table()) {
                for (name, spec) in entries {
                    deps.insert(name.as_str());
                    if let Some(package) = spec.get("package").and_then(|v| v.as_str()) {
                        deps.insert(package);
                    }
                }
            }
        }
    }
    deps
}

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

fn scan_source(source: &str, patterns: &[(String, Regex)]) -> Vec<String> {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/").unwrap());
    let production = source.split("#[cfg(test)]").next().unwrap_or_default();
    let text = BLOCK.replace_all(production, "");
    let text = text
        .lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    patterns
        .iter()
        .filter(|(_, pattern)| pattern.is_match(&text))
        .map(|(name, _)| name.clone())
        .collect()
}

fn check(root: &Path) -> Result<Vec<String>, String> {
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
            let mut files = Vec::new();
            source_files(&src, &mut files).map_err(|e| format!("{}: {e}", src.display()))?;
            // pathlib orders Windows paths by case-insensitive components.
            #[cfg(windows)]
            files.sort_by_cached_key(|p| {
                p.components()
                    .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
                    .collect::<Vec<_>>()
            });
            #[cfg(not(windows))]
            files.sort();
            for file in files {
                let text =
                    fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
                let path = file.strip_prefix(root).unwrap().display();
                for ident in scan_source(&text, &patterns) {
                    errors.push(format!("{path} references forbidden crate '{ident}'"));
                }
            }
        }
    }
    architecture(root, &mut errors)?;
    Ok(errors)
}

fn architecture(root: &Path, errors: &mut Vec<String>) -> Result<(), String> {
    let policy = root.join("architecture.toml");
    let limits: Table = if policy.exists() {
        toml::from_str(&fs::read_to_string(&policy).map_err(|e| e.to_string())?)
            .map_err(|e| format!("{}: {e}", policy.display()))?
    } else {
        Table::new()
    };
    let cap = |key: &str, path: &str| {
        limits
            .get(key)
            .and_then(|t| t.get(path))
            .and_then(|n| n.as_integer())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
    };
    let topic = Regex::new(r"(?i)parity|vaughan|liouville|goldbach[_-]barrier|pm[_-](success[_-]miner|barrier[_-]ledger)").unwrap();
    let workspace_path = root.join("Cargo.toml");
    if !workspace_path.is_file() {
        return Ok(());
    }
    let workspace: Table =
        toml::from_str(&fs::read_to_string(workspace_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if let Some(members) = workspace
        .get("workspace")
        .and_then(|t| t.get("members"))
        .and_then(|m| m.as_array())
    {
        for member in members.iter().filter_map(|m| m.as_str()) {
            if topic.is_match(member)
                || (limits.contains_key("members") && cap("members", member) == 0)
            {
                errors.push(format!(
                    "unapproved workspace member {member} (architecture RFC required)"
                ));
            }
        }
    }
    for base in ["crates", "tools"] {
        let dir = root.join(base);
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let dir = entry.map_err(|e| e.to_string())?.path();
            let src = dir.join("src");
            if !src.is_dir() {
                continue;
            }
            let core = base == "crates";
            if core {
                let manifest = dir.join("Cargo.toml");
                if !manifest.is_file() {
                    continue;
                }
                let table: Table =
                    toml::from_str(&fs::read_to_string(&manifest).map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?;
                for dep in production_deps(&table) {
                    let package = table
                        .get("dependencies")
                        .and_then(|t| t.get(dep))
                        .and_then(|d| d.get("package"))
                        .and_then(|p| p.as_str())
                        .unwrap_or(dep);
                    if topic.is_match(dep) || topic.is_match(package) {
                        errors.push(format!(
                            "{}: research dependency {package}",
                            manifest.display()
                        ));
                    }
                }
            }
            let mut files = Vec::new();
            source_files(&src, &mut files).map_err(|e| e.to_string())?;
            files.sort();
            for file in files {
                let path = file
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if path.contains("/tests/") || path.ends_with("/tests.rs") {
                    continue;
                }
                let text = fs::read_to_string(&file).map_err(|e| e.to_string())?;
                let n = text.lines().count();
                let limit = cap("lines", &path).max(1000);
                if n > limit {
                    errors.push(format!("{path}: {n} lines exceeds {limit} (#880)"));
                }
                if (path.contains("/mock/") || path.ends_with("/mock.rs")) && n > cap("mock", &path)
                {
                    errors.push(format!("{path}: new or expanded mock repository"));
                }
                if core {
                    let count = text
                        .lines()
                        .map(|l| topic.find_iter(l.split("//").next().unwrap()).count())
                        .sum::<usize>();
                    if count > cap("topic", &path) || topic.is_match(&path) {
                        errors.push(format!("{path}: research logic belongs in an external lab"));
                    }
                }
            }
        }
    }
    Ok(())
}

fn self_test() -> Result<(), Box<dyn std::error::Error>> {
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
    fs::write(root.join(source), "use pm_data::UnwiredRepository;\n")?;
    if !check(root)?
        .iter()
        .any(|e| e.ends_with("references forbidden crate 'pm_data'"))
    {
        return Err("missed pm-router source violation".into());
    }
    println!(
        "check_rust_layers.py --self-test: OK (1 positive + 7 negative boundary checks passed)"
    );
    Ok(())
}

fn main() -> ExitCode {
    let mut root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let mut test = false;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--self-test" {
            test = true;
        } else if arg == "--rust-root" {
            let Some(path) = args
                .next()
                .filter(|value| !value.to_string_lossy().starts_with('-'))
            else {
                eprintln!("--rust-root requires a path");
                return ExitCode::from(2);
            };
            root = path.into();
        } else if let Some(path) = arg.to_str().and_then(|s| s.strip_prefix("--rust-root=")) {
            root = PathBuf::from(path);
        } else if arg == "--help" || arg == "-h" {
            println!("Usage: check-rust-layers [--rust-root PATH] [--self-test]");
            return ExitCode::SUCCESS;
        } else {
            eprintln!("unknown argument: {}", arg.to_string_lossy());
            return ExitCode::from(2);
        }
    }
    let result = if test {
        self_test().map_err(|e| e.to_string())
    } else {
        check(&root).and_then(|errors| {
            if errors.is_empty() {
                println!("Rust 3-layer boundary check OK ({})", root.display());
                Ok(())
            } else {
                Err(format!(
                    "Rust layer boundary violations detected:\n  - {}",
                    errors.join("\n  - ")
                ))
            }
        })
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
