use super::LeanScanError;

pub(super) fn push_masked_char(out: &mut String, ch: char, char_width_spaces: bool) {
    if ch == '\n' {
        out.push('\n');
    } else if char_width_spaces {
        out.push(' ');
    } else {
        for _ in 0..ch.len_utf8() {
            out.push(' ');
        }
    }
}

pub(super) fn push_slice(out: &mut String, slice: &str, mask: bool, char_width_spaces: bool) {
    if !mask {
        out.push_str(slice);
    } else {
        for ch in slice.chars() {
            push_masked_char(out, ch, char_width_spaces);
        }
    }
}

/// Match a Lean 4 character literal (`'a'`, `'"'`, `'\\'`, `'\''`, `'\xHH'`, `'\uHHHH'`)
/// starting at index 0 of `rest`. Returns total byte length including both `'` quotes.
pub(super) fn match_lean_char_literal(rest: &str) -> Option<usize> {
    let after_open = rest.strip_prefix('\'')?;
    let mut chars = after_open.char_indices();
    let (_, first) = chars.next()?;
    let after_body = if first == '\\' {
        let (esc_idx, esc) = chars.next()?;
        let esc_end = esc_idx + esc.len_utf8();
        match esc {
            '\'' | '"' | '\\' | 'n' | 't' | 'r' | '0' => &after_open[esc_end..],
            'x' => {
                let hex = after_open.get(esc_end..esc_end + 2)?;
                if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                &after_open[esc_end + 2..]
            }
            'u' => {
                let hex = after_open.get(esc_end..esc_end + 4)?;
                if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                &after_open[esc_end + 4..]
            }
            _ => return None,
        }
    } else if matches!(first, '\'' | '\n' | '\r') {
        return None;
    } else {
        &after_open[first.len_utf8()..]
    };

    if after_body.starts_with('\'') {
        let consumed = rest.len() - after_body.len() + 1;
        Some(consumed)
    } else {
        None
    }
}

/// Match a Lean 4 raw string literal (`r#"..."#`, `r##"..."##`, ...) at index 0 of `rest`.
/// Lean 4 requires at least one `#` (`hashes >= 1`); bare `r"..."` is NOT a raw string literal.
/// Returns `Some((hashes, close_quote_offset, close_end_offset))` on match,
/// `Some(Err(UnclosedString))` if `r#+"` opened a raw string without closing `"#+`,
/// or `None` if `rest` does not start with a raw string opener.
pub(super) fn match_lean_raw_string(
    rest: &str,
) -> Option<Result<(usize, usize, usize), LeanScanError>> {
    let bytes = rest.as_bytes();
    if bytes.first() != Some(&b'r') {
        return None;
    }
    let mut hashes = 0usize;
    while bytes.get(1 + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if hashes == 0 || bytes.get(1 + hashes) != Some(&b'"') {
        return None;
    }
    let content_start = 1 + hashes + 1;
    let mut pos = content_start;
    while pos < bytes.len() {
        if bytes[pos] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(pos + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(Ok((hashes, pos, pos + 1 + hashes)));
            }
        }
        pos += 1;
    }
    Some(Err(LeanScanError::UnclosedString))
}

pub(super) fn scan_plain_string(
    source: &str,
    mut i: usize,
    out: &mut String,
    mask_strings: bool,
    char_width_spaces: bool,
) -> Result<usize, LeanScanError> {
    out.push('"');
    i += 1;
    let mut closed = false;
    while i < source.len() {
        let c = source[i..].chars().next().unwrap();
        match c {
            '\\' => {
                push_slice(out, "\\", mask_strings, char_width_spaces);
                i += 1;
                let Some(esc) = source[i..].chars().next() else {
                    return Err(LeanScanError::UnclosedString);
                };
                let esc_len = esc.len_utf8();
                push_slice(
                    out,
                    &source[i..i + esc_len],
                    mask_strings,
                    char_width_spaces,
                );
                i += esc_len;
            }
            '"' => {
                out.push('"');
                i += 1;
                closed = true;
                break;
            }
            _ => {
                let c_len = c.len_utf8();
                if mask_strings {
                    push_masked_char(out, c, char_width_spaces);
                } else {
                    out.push(c);
                }
                i += c_len;
            }
        }
    }
    if !closed {
        return Err(LeanScanError::UnclosedString);
    }
    Ok(i)
}
