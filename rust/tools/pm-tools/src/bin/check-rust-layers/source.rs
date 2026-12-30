use regex::Regex;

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

pub(super) fn scan_source(source: &str, patterns: &[(String, Regex)]) -> Vec<String> {
    let stripped = strip_comments_and_literals(source);
    let production = strip_cfg_test_items(&stripped);
    patterns
        .iter()
        .filter(|(_, pattern)| pattern.is_match(&production))
        .map(|(name, _)| name.clone())
        .collect()
}
