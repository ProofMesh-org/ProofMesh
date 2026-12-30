use super::{is_ident_boundary_char, lean_column_width, line_indent_at, match_keyword_at};

/// Find the outer `:=` belonging to a `have` header starting at `have_pos` whose `:` ends at
/// `after_colon`. Returns `(assign_start, assign_end)`.
pub(super) fn find_outer_assignment(
    code: &str,
    have_pos: usize,
    after_colon: usize,
) -> Option<(usize, usize)> {
    let header_indent = line_indent_at(code, have_pos);
    let mut stack: Vec<char> = Vec::new();

    for (rel, ch) in code[after_colon..].char_indices() {
        let abs = after_colon + rel;
        match ch {
            '(' => stack.push(')'),
            '[' => stack.push(']'),
            '{' => stack.push('}'),
            '⟨' => stack.push('⟩'),
            ')' | ']' | '}' | '⟩' => {
                if stack.pop() != Some(ch) {
                    return None;
                }
            }
            ':' if stack.is_empty() => {
                if code[abs..].starts_with(":=") {
                    return Some((abs, abs + 2));
                }
            }
            ';' if stack.is_empty() => return None,
            'h' if stack.is_empty() && match_keyword_at(code, abs, "have") => return None,
            '\n' if stack.is_empty() => {
                let rest = &code[abs + 1..];
                let ws_len = rest
                    .bytes()
                    .take_while(|b| *b == b' ' || *b == b'\t')
                    .count();
                let next_pos = abs + 1 + ws_len;
                if next_pos < code.len() {
                    let next_byte = code.as_bytes()[next_pos];
                    if next_byte != b'\r' && next_byte != b'\n' {
                        let next_indent = lean_column_width(&rest[..ws_len]);
                        if next_indent <= header_indent && !code[next_pos..].starts_with(":=") {
                            return None;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Check whether `code[assign_end..]` matches `\s*(by\s+)?sorry` followed by a valid terminator.
/// Returns `(had_by, sorry_start, sorry_end)`.
pub(super) fn match_sorry_rhs(code: &str, assign_end: usize) -> Option<(bool, usize, usize)> {
    let mut pos = assign_end;
    while let Some(ch) = code[pos..].chars().next() {
        if ch.is_whitespace() {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }

    let mut had_by = false;
    if code[pos..].starts_with("by") {
        let after_by = pos + 2;
        if let Some(ch) = code[after_by..].chars().next() {
            if ch.is_whitespace() {
                had_by = true;
                pos = after_by;
                while let Some(ws) = code[pos..].chars().next() {
                    if ws.is_whitespace() {
                        pos += ws.len_utf8();
                    } else {
                        break;
                    }
                }
            }
        }
    }

    if !code[pos..].starts_with("sorry") {
        return None;
    }
    let sorry_start = pos;
    let sorry_end = pos + "sorry".len();
    if code[sorry_end..]
        .chars()
        .next()
        .is_some_and(is_ident_boundary_char)
    {
        return None;
    }
    // Confirm only horizontal whitespace before line end or closing delimiter / `;`.
    let mut tail = sorry_end;
    while let Some(ch) = code[tail..].chars().next() {
        if matches!(ch, ' ' | '\t' | '\r') {
            tail += ch.len_utf8();
            continue;
        }
        if matches!(ch, '\n' | ';' | ')' | ']' | '}' | '⟩') {
            return Some((had_by, sorry_start, sorry_end));
        }
        return None;
    }
    Some((had_by, sorry_start, sorry_end))
}
