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

fn skip_comment(bytes: &[u8], i: usize) -> Option<usize> {
    let len = bytes.len();
    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
        let mut j = i + 2;
        while j < len && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j);
    }
    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
        let mut j = i + 2;
        let mut depth = 1usize;
        while j < len && depth > 0 {
            if bytes[j] == b'/' && bytes.get(j + 1) == Some(&b'*') {
                depth += 1;
                j += 2;
            } else if bytes[j] == b'*' && bytes.get(j + 1) == Some(&b'/') {
                depth -= 1;
                j += 2;
            } else {
                j += 1;
            }
        }
        return Some(j);
    }
    None
}

fn skip_literal(source: &str, i: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let prev_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');

    // Raw string literal: r#"..."#, br#"..."#, cr#"..."#
    let raw_start = if bytes[i] == b'r' && !prev_ident {
        Some(i + 1)
    } else if matches!(bytes[i], b'b' | b'c') && bytes.get(i + 1) == Some(&b'r') && !prev_ident {
        Some(i + 2)
    } else {
        None
    };
    if let Some(mut j) = raw_start {
        let mut hashes = 0usize;
        while j < len && bytes[j] == b'#' {
            hashes += 1;
            j += 1;
        }
        if j < len && bytes[j] == b'"' {
            j += 1;
            while j < len {
                if bytes[j] == b'"' {
                    let mut close = 0usize;
                    while close < hashes && bytes.get(j + 1 + close) == Some(&b'#') {
                        close += 1;
                    }
                    if close == hashes {
                        return Some(j + 1 + hashes);
                    }
                }
                j += 1;
            }
            return Some(len);
        }
    }

    // Normal / byte / c string literal: "...", b"...", c"..."
    let str_start = if bytes[i] == b'"' {
        Some(i + 1)
    } else if matches!(bytes[i], b'b' | b'c') && bytes.get(i + 1) == Some(&b'"') && !prev_ident {
        Some(i + 2)
    } else {
        None
    };
    if let Some(mut j) = str_start {
        while j < len {
            if bytes[j] == b'\\' {
                j += 1;
                if j < len {
                    j += source[j..].chars().next().unwrap().len_utf8();
                }
                continue;
            }
            if bytes[j] == b'"' {
                return Some(j + 1);
            }
            j += 1;
        }
        return Some(len);
    }

    // Char / byte literal (avoid consuming Rust lifetimes like 'a)
    let char_quote = if bytes[i] == b'\'' {
        Some(i)
    } else if bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'\'') && !prev_ident {
        Some(i + 1)
    } else {
        None
    };
    if let Some(q) = char_quote {
        if bytes.get(q + 1) == Some(&b'\\') {
            let mut j = q + 2;
            if j < len {
                j += source[j..].chars().next().unwrap().len_utf8();
            }
            while j < len && bytes[j] != b'\'' && bytes[j] != b'\n' {
                j += 1;
            }
            if j < len && bytes[j] == b'\'' {
                return Some(j + 1);
            }
        } else if let Some(ch) = source[q + 1..].chars().next() {
            let end = q + 1 + ch.len_utf8();
            if ch != '\'' && ch != '\n' && bytes.get(end) == Some(&b'\'') {
                return Some(end + 1);
            }
        }
    }

    None
}

fn strip_comments_and_literals(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        if let Some(end) = skip_comment(bytes, i) {
            for &b in &bytes[i..end] {
                if b == b'\n' {
                    out.push('\n');
                }
            }
            if bytes.get(i + 1) == Some(&b'*') {
                out.push(' ');
            }
            i = end;
            continue;
        }
        if let Some(end) = skip_literal(source, i) {
            let is_char =
                bytes[i] == b'\'' || (bytes[i] == b'b' && bytes.get(i + 1) == Some(&b'\''));
            out.push_str(if is_char { "''" } else { "\"\"" });
            for &b in &bytes[i..end] {
                if b == b'\n' {
                    out.push('\n');
                }
            }
            i = end;
            continue;
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_cfg_test_attr(attr_inner: &str) -> bool {
    let compact: String = attr_inner.chars().filter(|c| !c.is_whitespace()).collect();
    if compact == "cfg(test)" {
        return true;
    }
    let Some(all_args) = compact
        .strip_prefix("cfg(all(")
        .and_then(|s| s.strip_suffix("))"))
    else {
        return false;
    };
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in all_args.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            ',' if depth == 0 => {
                if &all_args[start..idx] == "test" {
                    return true;
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    depth == 0 && &all_args[start..] == "test"
}

fn strip_cfg_test_items(code: &str) -> String {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        if let Some(end) = skip_comment(bytes, i).or_else(|| skip_literal(code, i)) {
            out.push_str(&code[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'#' && bytes.get(i + 1) == Some(&b'[') {
            if let Some(attr_end) = skip_balanced(code, i + 1, b'[', b']') {
                if is_cfg_test_attr(&code[i + 2..attr_end - 1]) {
                    let mut j = attr_end;
                    // Skip whitespace, comments, and additional attributes on the same item.
                    loop {
                        while j < len && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if let Some(end) = skip_comment(bytes, j) {
                            j = end;
                            continue;
                        }
                        if bytes.get(j) == Some(&b'#') && bytes.get(j + 1) == Some(&b'[') {
                            if let Some(next_end) = skip_balanced(code, j + 1, b'[', b']') {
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
                        if let Some(end) = skip_comment(bytes, j).or_else(|| skip_literal(code, j))
                        {
                            j = end;
                            continue;
                        }
                        match bytes[j] {
                            b'{' => {
                                if bracket_depth == 0 && paren_depth == 0 {
                                    saw_brace = true;
                                }
                                depth += 1;
                                j += 1;
                            }
                            b'}' => {
                                j += 1;
                                if depth > 0 {
                                    depth -= 1;
                                    if depth == 0
                                        && bracket_depth == 0
                                        && paren_depth == 0
                                        && saw_brace
                                    {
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
                    // Avoid inflating production line counts when removing a whole-line test item.
                    let line_start = out.rfind('\n').map_or(0, |pos| pos + 1);
                    let at_line_start = out[line_start..].bytes().all(|b| b == b' ' || b == b'\t');
                    let mut tail = j;
                    while tail < len && matches!(bytes[tail], b' ' | b'\t') {
                        tail += 1;
                    }
                    let at_line_end = tail == len
                        || bytes[tail] == b'\n'
                        || (bytes[tail] == b'\r' && bytes.get(tail + 1) == Some(&b'\n'));
                    if at_line_start && at_line_end {
                        out.truncate(line_start);
                        if tail < len {
                            tail += if bytes[tail] == b'\r' { 2 } else { 1 };
                        }
                        i = tail;
                    } else {
                        out.push(' ');
                        i = j;
                    }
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

fn skip_balanced(source: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(start) != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if let Some(end) = skip_comment(bytes, i).or_else(|| skip_literal(source, i)) {
            i = end;
            continue;
        }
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
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        if let Some(end) = skip_comment(bytes, i) {
            for &b in &bytes[i..end] {
                if b == b'\n' {
                    out.push('\n');
                }
            }
            i = end;
            continue;
        }
        if let Some(end) = skip_literal(source, i) {
            out.push_str(&source[i..end]);
            i = end;
            continue;
        }
        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_test_module(path: &str) -> bool {
    path.contains("/tests/")
        || path.ends_with("/tests.rs")
        || path.ends_with("_tests.rs")
        || path.contains("_tests/")
}

fn architecture(root: &Path, errors: &mut Vec<String>) -> Result<(), String> {
    let pattern = concat!(
        "(?i:parity|vaughan|liouville|goldbach|grh[_-]|riemann",
        "|task[_-]breaker|reflux[_-]congestion|catalogue-paused",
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
                let text = fs::read_to_string(&file).map_err(|e| e.to_string())?;
                let total_lines = text.lines().count();
                if !is_test_module(&path) {
                    let prod_lines = strip_cfg_test_items(&text).lines().count();
                    let limit = cap("lines", &path).max(1000);
                    if prod_lines > limit {
                        errors.push(format!("{path}: {prod_lines} lines exceeds {limit} (#880)"));
                    }
                }
                if (path.contains("/mock/") || path.ends_with("/mock.rs"))
                    && total_lines > cap("mock", &path)
                {
                    errors.push(format!("{path}: new or expanded mock repository"));
                }
                if core && !is_test_module(&path) {
                    let stripped = strip_cfg_test_items(&strip_comments(&text));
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
    // Verify *_tests.rs and *_tests/foo.rs are exempt from the line-count limit.
    let suffix_test = root.join("crates/pm-service/src/presence_tests.rs");
    let subdir_test = root.join("crates/pm-service/src/presence_tests/helpers.rs");
    fs::create_dir_all(subdir_test.parent().unwrap())?;
    let oversized = "fn t() {}\n".repeat(1050);
    fs::write(&suffix_test, &oversized)?;
    fs::write(&subdir_test, &oversized)?;
    if !check(root)?.is_empty() {
        return Err("*_tests.rs or *_tests/ failed test-module exemption".into());
    }
    fs::remove_file(&suffix_test)?;
    fs::remove_file(&subdir_test)?;
    // Verify inline #[cfg(test)] lines & topic terms are excluded from production checks,
    // while oversized production code is still blocked.
    let inline_tests = format!(
        "{}\n#[cfg(test)]\nmod tests {{\n    const B: &str = \"}}}} Vaughan goldbach_barrier\";\n{}}}\n",
        "pub fn prod() {}\n".repeat(100),
        "    fn t() {}\n".repeat(1050),
    );
    fs::write(&service_src, inline_tests)?;
    if !check(root)?.is_empty() {
        return Err("inline #[cfg(test)] block inflated production lines or topic scan".into());
    }
    fs::write(
        &service_src,
        format!(
            "{}\n#[cfg(test)]\nmod tests {{}}\n",
            "pub fn prod() {}\n".repeat(1001)
        ),
    )?;
    if !check(root)?
        .iter()
        .any(|e| e.contains("lines exceeds 1000 (#880)"))
    {
        return Err("oversized production file with #[cfg(test)] was not blocked".into());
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
