//! Enforce production dependency and source boundaries without building the target workspace.
use regex::Regex;
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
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

fn strip_comments_and_literals(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        // Line comment
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        // Raw string literal: r#"..."# or br#"..."# or cr#"..."#
        let raw_start = if bytes[i] == b'r' {
            Some(i + 1)
        } else if matches!(bytes[i], b'b' | b'c') && bytes.get(i + 1) == Some(&b'r') {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let prev_ident =
                i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_ident {
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    j += 1;
                    out.push_str("\"\"");
                    while j < len {
                        if bytes[j] == b'"' {
                            let mut close = 0usize;
                            while close < hashes && bytes.get(j + 1 + close) == Some(&b'#') {
                                close += 1;
                            }
                            if close == hashes {
                                j += 1 + hashes;
                                break;
                            }
                        }
                        if bytes[j] == b'\n' {
                            out.push('\n');
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
        }
        // Normal / byte / c string literal
        let str_start = if bytes[i] == b'"' {
            Some(i + 1)
        } else if matches!(bytes[i], b'b' | b'c')
            && bytes.get(i + 1) == Some(&b'"')
            && !(i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = str_start {
            out.push_str("\"\"");
            while j < len {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(len);
                    continue;
                }
                if bytes[j] == b'"' {
                    j += 1;
                    break;
                }
                if bytes[j] == b'\n' {
                    out.push('\n');
                }
                j += 1;
            }
            i = j;
            continue;
        }
        // Char / byte literal (avoid consuming Rust lifetimes like 'a)
        let char_quote = if bytes[i] == b'\'' {
            Some(i)
        } else if bytes[i] == b'b'
            && bytes.get(i + 1) == Some(&b'\'')
            && !(i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            Some(i + 1)
        } else {
            None
        };
        if let Some(q) = char_quote {
            if bytes.get(q + 1) == Some(&b'\\') {
                let mut j = q + 2;
                while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
                    j += 1;
                }
                if j < len && bytes[j] == b'\'' {
                    out.push_str("''");
                    i = j + 1;
                    continue;
                }
            } else if let Some(ch) = source[q + 1..].chars().next() {
                let end = q + 1 + ch.len_utf8();
                if ch != '\'' && ch != '\n' && bytes.get(end) == Some(&b'\'') {
                    out.push_str("''");
                    i = end + 1;
                    continue;
                }
            }
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_cfg_test_items(code: &str) -> String {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        if bytes[i] == b'#' && bytes.get(i + 1) == Some(&b'[') {
            if let Some(attr_end) = skip_balanced(bytes, i + 1, b'[', b']') {
                let inner: String = code[i + 2..attr_end - 1]
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                if inner == "cfg(test)" {
                    let mut j = attr_end;
                    // Skip any additional attributes attached to the same item.
                    loop {
                        while j < len && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if bytes.get(j) == Some(&b'#') && bytes.get(j + 1) == Some(&b'[') {
                            if let Some(next_end) = skip_balanced(bytes, j + 1, b'[', b']') {
                                j = next_end;
                                continue;
                            }
                        }
                        break;
                    }
                    // Skip the single item governed by #[cfg(test)] (up to matching '}' or ';').
                    let mut depth = 0usize;
                    let mut bracket_depth = 0usize;
                    let mut paren_depth = 0usize;
                    let mut saw_brace = false;
                    while j < len {
                        match bytes[j] {
                            b'{' => {
                                depth += 1;
                                saw_brace = true;
                                j += 1;
                            }
                            b'}' => {
                                j += 1;
                                if depth > 0 {
                                    depth -= 1;
                                    if depth == 0 && saw_brace {
                                        break;
                                    }
                                }
                            }
                            b'[' => {
                                bracket_depth += 1;
                                j += 1;
                            }
                            b']' => {
                                bracket_depth = bracket_depth.saturating_sub(1);
                                j += 1;
                            }
                            b'(' => {
                                paren_depth += 1;
                                j += 1;
                            }
                            b')' => {
                                paren_depth = paren_depth.saturating_sub(1);
                                j += 1;
                            }
                            b';' if depth == 0
                                && bracket_depth == 0
                                && paren_depth == 0
                                && !saw_brace =>
                            {
                                j += 1;
                                break;
                            }
                            _ => j += 1,
                        }
                    }
                    out.push('\n');
                    i = j;
                    continue;
                }
            }
        }
        let ch = code[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn skip_balanced(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
    if bytes.get(start) != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == open {
            depth += 1;
        } else if bytes[i] == close {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn scan_source(source: &str, patterns: &[(String, Regex)]) -> Vec<String> {
    let stripped = strip_comments_and_literals(source);
    let production = strip_cfg_test_items(&stripped);
    patterns
        .iter()
        .filter(|(_, pattern)| pattern.is_match(&production))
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
    Ok(errors)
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
