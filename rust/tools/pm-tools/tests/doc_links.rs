//! Lightweight local link, line-range, and GFM heading-anchor check for active Markdown docs.
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

static LINE_FRAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^L(\d+)(?:-L(\d+))?$").unwrap());
static HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#{1,6}(?:[ \t]+(.*)|[ \t]*)$").unwrap());
static TRAILING_HASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]+#+$").unwrap());
static INLINE_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").unwrap());

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn collect_active_markdown_files(root: &Path) -> Vec<PathBuf> {
    let archive_dir = root.join("docs").join("archive");
    let mut stack = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
            .map(|res| res.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                if path == archive_dir {
                    continue;
                }
                if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    (n.starts_with('.') && n != ".github")
                        || matches!(
                            n,
                            "target"
                                | "node_modules"
                                | "venv"
                                | "build"
                                | "dist"
                                | "__pycache__"
                                | "goldbach-work"
                                | "data"
                                | "secrets"
                        )
                }) {
                    continue;
                }
                stack.push(path);
            } else if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[derive(Default)]
struct FenceState {
    active: Option<(char, usize)>,
}

impl FenceState {
    fn step(&mut self, line: &str) -> bool {
        let trimmed = line.trim_start();
        if let Some((fc, flen)) = self.active {
            let count = trimmed.chars().take_while(|&c| c == fc).count();
            if count >= flen && trimmed[count * fc.len_utf8()..].trim().is_empty() {
                self.active = None;
            }
            return true;
        }
        let Some(first) = trimmed.chars().next() else {
            return false;
        };
        if first != '`' && first != '~' {
            return false;
        }
        let count = trimmed.chars().take_while(|&c| c == first).count();
        if count < 3 {
            return false;
        }
        let rest = &trimmed[count * first.len_utf8()..];
        if first == '`' && rest.contains('`') {
            return false;
        }
        self.active = Some((first, count));
        true
    }
}

fn strip_inline_code(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let ch_len = line[i + 1..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&line[i..i + 1 + ch_len]);
            i += 1 + ch_len;
            continue;
        }
        if bytes[i] == b'`' {
            let mut n = 0;
            while i + n < bytes.len() && bytes[i + n] == b'`' {
                n += 1;
            }
            let mut j = i + n;
            let mut matched = None;
            while j < bytes.len() {
                if bytes[j] == b'`' {
                    let mut m = 0;
                    while j + m < bytes.len() && bytes[j + m] == b'`' {
                        m += 1;
                    }
                    if m == n {
                        matched = Some(j + m);
                        break;
                    }
                    j += m;
                } else {
                    j += 1;
                }
            }
            if let Some(end) = matched {
                out.push(' ');
                i = end;
                continue;
            }
            out.push_str(&line[i..i + n]);
            i += n;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn normalize_link_target(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let url = if let Some(after) = s.strip_prefix('<') {
        after.split('>').next()?.trim()
    } else {
        s.split(char::is_whitespace).next()?.trim()
    };
    if url.is_empty() {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        return None;
    }
    Some(url.to_string())
}

fn extract_link_targets(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut targets = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let ch_len = line[i + 1..].chars().next().map_or(1, char::len_utf8);
            i += 1 + ch_len;
            continue;
        }
        if bytes[i] == b'[' {
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < bytes.len() && depth > 0 {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    let ch_len = line[j + 1..].chars().next().map_or(1, char::len_utf8);
                    j += 1 + ch_len;
                    continue;
                }
                match bytes[j] {
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 && j < bytes.len() && bytes[j] == b'(' {
                let inner_label = &line[i + 1..j - 1];
                if inner_label.contains('[') {
                    targets.extend(extract_link_targets(inner_label));
                }
                let mut p_depth = 1usize;
                let mut k = j + 1;
                let mut in_angle = false;
                let mut at_target_start = true;
                while k < bytes.len() && p_depth > 0 {
                    if bytes[k] == b'\\' && k + 1 < bytes.len() {
                        let ch_len = line[k + 1..].chars().next().map_or(1, char::len_utf8);
                        k += 1 + ch_len;
                        at_target_start = false;
                        continue;
                    }
                    match bytes[k] {
                        b'<' if at_target_start => {
                            in_angle = true;
                            at_target_start = false;
                        }
                        b'>' if in_angle => in_angle = false,
                        b'(' if !in_angle => {
                            p_depth += 1;
                            at_target_start = false;
                        }
                        b')' if !in_angle => p_depth -= 1,
                        b if at_target_start && b.is_ascii_whitespace() => {}
                        _ => at_target_start = false,
                    }
                    k += 1;
                }
                if p_depth == 0 {
                    if let Some(target) = normalize_link_target(&line[j + 1..k - 1]) {
                        targets.push(target);
                    }
                    i = k;
                    continue;
                }
            }
        }
        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }
    targets
}

fn gfm_heading_slugs(text: &str) -> HashSet<String> {
    let mut fence = FenceState::default();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut slugs = HashSet::new();

    for line in text.lines() {
        if fence.step(line) {
            continue;
        }
        let trimmed = line.trim_start();
        let Some(caps) = HEADING_RE.captures(trimmed) else {
            continue;
        };
        let raw = caps.get(1).map_or("", |m| m.as_str()).trim();
        let stripped = TRAILING_HASH_RE.replace(raw, "");
        let plain = INLINE_LINK_RE
            .replace_all(stripped.trim(), "$1")
            .replace('`', "");

        let mut base = String::new();
        for ch in plain.to_lowercase().chars() {
            if ch == ' ' || ch == '-' {
                base.push('-');
            } else if ch.is_alphanumeric() || ch == '_' {
                base.push(ch);
            }
        }
        let idx = counts.entry(base.clone()).or_insert(0);
        let slug = if *idx == 0 {
            base
        } else {
            format!("{base}-{}", *idx)
        };
        *idx += 1;
        slugs.insert(slug);
    }
    slugs
}

#[test]
fn active_markdown_links_and_anchors_resolve() {
    let repo_root = root();
    let files = collect_active_markdown_files(&repo_root);
    assert!(!files.is_empty(), "no active markdown files found");

    let mut slug_cache: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut line_cache: HashMap<PathBuf, usize> = HashMap::new();
    let mut errors = Vec::new();

    for source in &files {
        let rel_source = source.strip_prefix(&repo_root).unwrap_or(source);
        let text = fs::read_to_string(source)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", source.display()));
        let mut fence = FenceState::default();

        for (idx, line) in text.lines().enumerate() {
            if fence.step(line) {
                continue;
            }
            let cleaned = strip_inline_code(line);
            for target in extract_link_targets(&cleaned) {
                let (path_part, fragment) = match target.split_once('#') {
                    Some((p, f)) => (p, Some(f)),
                    None => (target.as_str(), None),
                };
                let resolved = if path_part.is_empty() {
                    source.clone()
                } else {
                    let decoded = path_part.replace("%20", " ");
                    if let Some(repo_rel) = decoded.strip_prefix('/') {
                        repo_root.join(repo_rel)
                    } else {
                        source.parent().unwrap().join(&decoded)
                    }
                };
                if !resolved.exists() {
                    errors.push(format!(
                        "{}:{}: broken link `{target}`",
                        rel_source.display(),
                        idx + 1
                    ));
                    continue;
                }
                let Some(frag) = fragment.filter(|f| !f.is_empty()) else {
                    continue;
                };
                if resolved.is_dir() {
                    errors.push(format!(
                        "{}:{}: directory target cannot have fragment `{target}`",
                        rel_source.display(),
                        idx + 1
                    ));
                    continue;
                }
                if let Some(caps) = LINE_FRAG_RE.captures(frag) {
                    let total_lines = *line_cache.entry(resolved.clone()).or_insert_with(|| {
                        fs::read_to_string(&resolved)
                            .map(|s| s.lines().count())
                            .unwrap_or(0)
                    });
                    let start: usize = caps[1].parse().unwrap_or(0);
                    let end: usize = caps
                        .get(2)
                        .map_or(start, |m| m.as_str().parse().unwrap_or(0));
                    if start == 0 || end < start || end > total_lines {
                        errors.push(format!(
                            "{}:{}: line fragment `{target}` out of range (total lines: {total_lines})",
                            rel_source.display(),
                            idx + 1
                        ));
                    }
                } else if resolved
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
                {
                    let slugs = slug_cache.entry(resolved.clone()).or_insert_with(|| {
                        let content = fs::read_to_string(&resolved).unwrap_or_default();
                        gfm_heading_slugs(&content)
                    });
                    if !slugs.contains(frag) {
                        errors.push(format!(
                            "{}:{}: missing anchor `{target}`",
                            rel_source.display(),
                            idx + 1
                        ));
                    }
                }
            }
        }
    }

    assert!(
        errors.is_empty(),
        "broken active markdown links/anchors ({}):\n{}",
        errors.len(),
        errors.join("\n")
    );
}

#[test]
fn parser_and_gfm_slug_unit_checks() {
    let sample = "\
# Title `Code` & [Link](other.md)
## 重复标题
## 重复标题
```markdown
## Ignored Heading
[ignored](missing.md)
```
~~~
[also-ignored](missing2.md)
~~~
Inline `[ignored](missing3.md)` and `` `[also](missing4.md)` ``.
Keep [valid](<path with space.md> \"title\") and ![img](pic.png 'pic') and [self](#重复标题-1).
";
    let slugs = gfm_heading_slugs(sample);
    assert!(slugs.contains("title-code--link"));
    assert!(slugs.contains("重复标题"));
    assert!(slugs.contains("重复标题-1"));
    assert!(!slugs.contains("ignored-heading"));

    let mut fence = FenceState::default();
    let mut extracted = Vec::new();
    for line in sample.lines() {
        if fence.step(line) {
            continue;
        }
        let cleaned = strip_inline_code(line);
        extracted.extend(extract_link_targets(&cleaned));
    }
    assert_eq!(
        extracted,
        vec!["other.md", "path with space.md", "pic.png", "#重复标题-1"]
    );
}
