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
                let mut j = q + 3;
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

fn strip_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    while i < len {
        let ch = bytes[i];
        if ch == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if ch == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push(b'\n');
                    }
                    i += 1;
                }
            }
            continue;
        }
        let prev_id = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let is_raw = ch == b'r' || (ch == b'b' && i + 1 < len && bytes[i + 1] == b'r');
        if !prev_id && is_raw {
            let mut j = i + if ch == b'b' { 2 } else { 1 };
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                out.extend_from_slice(&bytes[i..=j]);
                i = j + 1;
                while i < len {
                    if bytes[i] == b'"' {
                        let mut k = i + 1;
                        let mut seen = 0usize;
                        while seen < hashes && k < len && bytes[k] == b'#' {
                            seen += 1;
                            k += 1;
                        }
                        if seen == hashes {
                            out.extend_from_slice(&bytes[i..k]);
                            i = k;
                            break;
                        }
                    }
                    out.push(bytes[i]);
                    i += 1;
                }
                continue;
            }
        }
        if ch == b'\'' {
            if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                out.extend_from_slice(&bytes[i..i + 4]);
                i += 4;
                continue;
            }
            if i + 2 < len && bytes[i + 2] == b'\'' && bytes[i + 1] != b'\'' {
                out.extend_from_slice(&bytes[i..i + 3]);
                i += 3;
                continue;
            }
        }
        if ch == b'"' {
            out.push(ch);
            i += 1;
            while i < len {
                let c = bytes[i];
                out.push(c);
                i += 1;
                if c == b'\\' && i < len {
                    out.push(bytes[i]);
                    i += 1;
                } else if c == b'"' {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    String::from_utf8(out).expect("ASCII comment stripping preserves UTF-8")
}

fn architecture(root: &Path, errors: &mut Vec<String>) -> Result<(), String> {
    let pattern = concat!(
        "(?i:parity|vaughan|liouville|goldbach[_-]barrier",
        "|pm[_-](?:success[_-]miner|barrier[_-]ledger))",
    );
    let topic = Regex::new(pattern).unwrap();
    let workspace_path = root.join("Cargo.toml");
    if !workspace_path.is_file() {
        return Ok(());
    }
    let workspace: Table =
        toml::from_str(&fs::read_to_string(workspace_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let members: Vec<&str> = workspace
        .get("workspace")
        .and_then(|t| t.get("members"))
        .and_then(|m| m.as_array())
        .map(|arr| arr.iter().filter_map(|m| m.as_str()).collect())
        .unwrap_or_default();
    let has_concrete_members = members.iter().any(|m| !m.contains('*'));
    let policy = root.join("architecture.toml");
    let limits: Table = if policy.is_file() {
        toml::from_str(&fs::read_to_string(&policy).map_err(|e| e.to_string())?)
            .map_err(|e| format!("{}: {e}", policy.display()))?
    } else {
        if has_concrete_members {
            let display = policy.display();
            errors.push(format!("missing architecture policy at {display}"));
        }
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
    if !members.is_empty() {
        let enforce_members = has_concrete_members || limits.contains_key("members");
        for member in &members {
            if topic.is_match(member) || (enforce_members && cap("members", member) == 0) {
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
                let is_test_module = path.contains("/tests/") || path.ends_with("/tests.rs");
                let text = fs::read_to_string(&file).map_err(|e| e.to_string())?;
                let n = text.lines().count();
                if !is_test_module {
                    let limit = cap("lines", &path).max(1000);
                    if n > limit {
                        errors.push(format!("{path}: {n} lines exceeds {limit} (#880)"));
                    }
                }
                if (path.contains("/mock/") || path.ends_with("/mock.rs")) && n > cap("mock", &path)
                {
                    errors.push(format!("{path}: new or expanded mock repository"));
                }
                if core {
                    let stripped = strip_comments(&text);
                    let count = topic.find_iter(&stripped).count();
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
    fs::write(root.join(source), "")?;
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
