#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeanDiagSeverity {
    Error,
    Warning,
    Info,
}

fn parse_lean_diag_severity(line: &str) -> Option<LeanDiagSeverity> {
    let trimmed = line.trim_start();
    for (marker, sev) in [
        (": error", LeanDiagSeverity::Error),
        (": warning", LeanDiagSeverity::Warning),
        (": info", LeanDiagSeverity::Info),
    ] {
        let mut search_from = 0;
        while let Some(rel) = trimmed[search_from..].find(marker) {
            let idx = search_from + rel;
            let tail = &trimmed[idx + marker.len()..];
            let valid_tail =
                tail.is_empty() || matches!(tail.as_bytes().first(), Some(b':' | b'(' | b' '));
            if valid_tail {
                let prefix = &trimmed[..idx];
                if let Some((before_col, col_str)) = prefix.rsplit_once(':') {
                    if let Some((file_part, line_str)) = before_col.rsplit_once(':') {
                        if !file_part.is_empty()
                            && !line_str.is_empty()
                            && !col_str.is_empty()
                            && line_str.bytes().all(|b| b.is_ascii_digit())
                            && col_str.bytes().all(|b| b.is_ascii_digit())
                        {
                            return Some(sev);
                        }
                    }
                }
            }
            search_from = idx + marker.len();
        }
    }
    None
}

fn is_runtime_abort_line(line: &str) -> bool {
    let low = line.trim_start().to_lowercase();
    low.starts_with("bwrap:")
        || low.contains("error while loading shared libraries")
        || low.contains("cannot open shared object file")
        || low.contains("out of memory")
        || low.contains("std::bad_alloc")
        || low.contains("memory_exception")
        || low.contains("terminate called")
}

fn truncate_chars_with_ellipsis(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_none() {
        head
    } else if max_chars > 3 {
        let mut cut: String = head.chars().take(max_chars - 3).collect();
        cut.push_str("...");
        cut
    } else {
        head
    }
}

/// Builds a bounded diagnostic snippet that prioritizes Lean `error:` blocks
/// (and runtime/sandbox abort lines) ahead of deprecation/linter warnings so
/// lengthy warning preambles never truncate the actual failure reason.
pub fn extract_diagnostic_snippet(stdout_buf: &str, stderr_buf: &str, max_chars: usize) -> String {
    let mut blocks: Vec<(Option<LeanDiagSeverity>, Vec<&str>)> = Vec::new();
    for stream in [stderr_buf, stdout_buf] {
        let mut current: Option<(Option<LeanDiagSeverity>, Vec<&str>)> = None;
        for line in stream.lines() {
            if let Some(sev) = parse_lean_diag_severity(line) {
                if let Some(prev) = current.take() {
                    blocks.push(prev);
                }
                current = Some((Some(sev), vec![line]));
            } else if matches!(
                current.as_ref().and_then(|(s, _)| *s),
                Some(LeanDiagSeverity::Warning | LeanDiagSeverity::Info)
            ) && is_runtime_abort_line(line)
            {
                if let Some(prev) = current.take() {
                    blocks.push(prev);
                }
                current = Some((None, vec![line]));
            } else if let Some((_, ref mut lines)) = current {
                lines.push(line);
            } else if !line.trim().is_empty() {
                current = Some((None, vec![line]));
            }
        }
        if let Some(prev) = current.take() {
            blocks.push(prev);
        }
    }

    let mut error_blocks: Vec<String> = Vec::new();
    let mut raw_blocks: Vec<String> = Vec::new();
    let mut warning_count = 0usize;
    let mut info_count = 0usize;

    for (sev, lines) in blocks {
        let text = lines.join("\n");
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        match sev {
            Some(LeanDiagSeverity::Error) => error_blocks.push(trimmed.to_owned()),
            Some(LeanDiagSeverity::Warning) => warning_count += 1,
            Some(LeanDiagSeverity::Info) => info_count += 1,
            None => raw_blocks.push(trimmed.to_owned()),
        }
    }

    let omitted_trailer = match (warning_count, info_count) {
        (0, 0) => String::new(),
        (w, 0) => format!("\n[... {w} warning(s) omitted]"),
        (0, i) => format!("\n[... {i} info message(s) omitted]"),
        (w, i) => format!("\n[... {w} warning(s) and {i} info message(s) omitted]"),
    };

    let prioritized = if !error_blocks.is_empty() {
        let mut parts = error_blocks;
        parts.extend(raw_blocks);
        Some(parts.join("\n"))
    } else if !raw_blocks.is_empty() {
        Some(raw_blocks.join("\n"))
    } else {
        None
    };

    if let Some(body) = prioritized {
        if omitted_trailer.is_empty() {
            return truncate_chars_with_ellipsis(&body, max_chars);
        }
        let trailer_len = omitted_trailer.chars().count();
        if max_chars > trailer_len + 16 {
            let mut out = truncate_chars_with_ellipsis(&body, max_chars - trailer_len);
            out.push_str(&omitted_trailer);
            return out;
        }
        return truncate_chars_with_ellipsis(&body, max_chars);
    }

    let fallback = format!("{stderr_buf}\n{stdout_buf}");
    truncate_chars_with_ellipsis(fallback.trim(), max_chars)
}
