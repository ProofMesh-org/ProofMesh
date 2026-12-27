use super::is_ident_continue;
use pm_domain::DomainError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeanScanError {
    UnbalancedComment,
    UnclosedString,
    UnclosedQuotedIdent,
}

impl LeanScanError {
    pub(super) fn into_skeleton_error(self) -> DomainError {
        match self {
            Self::UnbalancedComment => {
                DomainError::BadRequest("unbalanced comment in skeleton".into())
            }
            Self::UnclosedString => {
                DomainError::BadRequest("unclosed string literal in skeleton".into())
            }
            Self::UnclosedQuotedIdent => {
                DomainError::BadRequest("unclosed quoted identifier in skeleton".into())
            }
        }
    }

    pub(super) fn into_fragment_error(self, name: &str) -> DomainError {
        match self {
            Self::UnbalancedComment => {
                DomainError::BadRequest(format!("{name}: unbalanced comment in fragment"))
            }
            Self::UnclosedString => {
                DomainError::BadRequest(format!("{name}: unclosed string literal in fragment"))
            }
            Self::UnclosedQuotedIdent => {
                DomainError::BadRequest(format!("{name}: unclosed quoted identifier in fragment"))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexMode {
    Normal,
    InterpString,
    InterpExpr { brace_depth: usize },
}

fn push_masked_char(out: &mut String, ch: char, char_width_spaces: bool) {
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

fn push_slice(out: &mut String, slice: &str, mask: bool, char_width_spaces: bool) {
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
fn match_lean_char_literal(rest: &str) -> Option<usize> {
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
fn match_lean_raw_string(rest: &str) -> Option<Result<(usize, usize, usize), LeanScanError>> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterpState {
    None,
    /// Next `"` (after optional whitespace/comments) opens an interpolated string.
    Ready,
    /// Saw `trace` / `Macro.trace` / `trace_goal`; waiting for `[` before `]`.
    ExpectTraceBracket,
    /// Inside `[...]` after `trace` / `Macro.trace` / `trace_goal`.
    InTraceBracket {
        depth: usize,
    },
    /// Waiting for `remaining` atomic arguments before an interpolated string
    /// (for `throwErrorAt`, `throwNamedError*`, `logNamed*`).
    PendingArgs {
        remaining: u8,
        in_dotted_ident: bool,
    },
    /// Inside a balanced `(...)` / `[...]` argument of `PendingArgs`.
    InArgGroup {
        remaining: u8,
        open: char,
        close: char,
        depth: usize,
    },
}

fn interp_state_for_ident(ident: &str) -> InterpState {
    match ident {
        "s!" | "m!" | "f!" | "v!" | "println!" | "dbg_trace" | "throwError" | "reportIssue!"
        | "reportDbgIssue!" | "reportEMatchIssue!" => InterpState::Ready,
        "trace" | "trace_goal" => InterpState::ExpectTraceBracket,
        "throwErrorAt" | "throwNamedError" | "logNamedError" | "logNamedWarning" => {
            InterpState::PendingArgs {
                remaining: 1,
                in_dotted_ident: false,
            }
        }
        "throwNamedErrorAt" | "logNamedErrorAt" | "logNamedWarningAt" => InterpState::PendingArgs {
            remaining: 2,
            in_dotted_ident: false,
        },
        _ => InterpState::None,
    }
}

fn finish_pending_arg(remaining: u8) -> InterpState {
    if remaining <= 1 {
        InterpState::Ready
    } else {
        InterpState::PendingArgs {
            remaining: remaining - 1,
            in_dotted_ident: false,
        }
    }
}

pub(super) fn scan_lean_source(
    source: &str,
    mask_strings: bool,
    char_width_spaces: bool,
) -> Result<String, LeanScanError> {
    let mut out = String::with_capacity(source.len());
    let mut modes = vec![LexMode::Normal];
    let mut i = 0usize;
    let mut prev_is_ident_char = false;
    let mut interp_state = InterpState::None;

    while i < source.len() {
        let current_mode = *modes.last().expect("lexer mode stack non-empty");
        if current_mode == LexMode::InterpString {
            let ch = source[i..].chars().next().unwrap();
            match ch {
                '\\' => {
                    push_slice(&mut out, "\\", mask_strings, char_width_spaces);
                    i += 1;
                    let Some(esc) = source[i..].chars().next() else {
                        return Err(LeanScanError::UnclosedString);
                    };
                    let esc_len = esc.len_utf8();
                    push_slice(
                        &mut out,
                        &source[i..i + esc_len],
                        mask_strings,
                        char_width_spaces,
                    );
                    i += esc_len;
                }
                '"' => {
                    out.push('"');
                    i += 1;
                    modes.pop();
                    prev_is_ident_char = false;
                    interp_state = InterpState::None;
                }
                '{' => {
                    out.push('{');
                    i += 1;
                    modes.push(LexMode::InterpExpr { brace_depth: 0 });
                    prev_is_ident_char = false;
                    interp_state = InterpState::None;
                }
                _ => {
                    let ch_len = ch.len_utf8();
                    if mask_strings {
                        push_masked_char(&mut out, ch, char_width_spaces);
                    } else {
                        out.push(ch);
                    }
                    i += ch_len;
                }
            }
            continue;
        }

        let rest = &source[i..];

        // Line comment `-- ...`
        if rest.starts_with("--") {
            push_slice(&mut out, "--", true, char_width_spaces);
            i += 2;
            while i < source.len() {
                let ch = source[i..].chars().next().unwrap();
                if ch == '\n' {
                    break;
                }
                push_masked_char(&mut out, ch, char_width_spaces);
                i += ch.len_utf8();
            }
            prev_is_ident_char = false;
            if let InterpState::PendingArgs {
                remaining,
                in_dotted_ident: true,
            } = interp_state
            {
                interp_state = finish_pending_arg(remaining);
            }
            continue;
        }

        // Orphan block comment terminator `-/`
        if rest.starts_with("-/") {
            return Err(LeanScanError::UnbalancedComment);
        }

        // Nested block comment `/- ... -/` matching Lean 4 `Basic.lean:578-585`:
        // depth-0 `/-` always consumes the 3rd character before entering depth 1
        // (so `/-/- -/` closes at `-/` instead of nesting to depth 2).
        if rest.starts_with("/-") {
            let mut depth = 1usize;
            out.push_str("  ");
            i += 2;
            let Some(third) = source[i..].chars().next() else {
                return Err(LeanScanError::UnbalancedComment);
            };
            push_masked_char(&mut out, third, char_width_spaces);
            i += third.len_utf8();
            while i < source.len() && depth > 0 {
                if source[i..].starts_with("/-") {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if source[i..].starts_with("-/") {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                } else {
                    let ch = source[i..].chars().next().unwrap();
                    push_masked_char(&mut out, ch, char_width_spaces);
                    i += ch.len_utf8();
                }
            }
            if depth > 0 {
                return Err(LeanScanError::UnbalancedComment);
            }
            prev_is_ident_char = false;
            if let InterpState::PendingArgs {
                remaining,
                in_dotted_ident: true,
            } = interp_state
            {
                interp_state = finish_pending_arg(remaining);
            }
            continue;
        }

        let ch = rest.chars().next().unwrap();

        // Guillemet identifier `«...»` (preserves `--`, `/-`, `"` inside identifier;
        // rejects embedded newlines fail-closed so line-based and token-based guards stay in sync).
        if ch == '«' {
            let open_len = '«'.len_utf8();
            let after_open = &rest[open_len..];
            let mut close_end = None;
            for (rel, c) in after_open.char_indices() {
                if matches!(c, '«' | '\n' | '\r') {
                    return Err(LeanScanError::UnclosedQuotedIdent);
                }
                if c == '»' {
                    close_end = Some(i + open_len + rel + '»'.len_utf8());
                    break;
                }
            }
            let Some(end) = close_end else {
                return Err(LeanScanError::UnclosedQuotedIdent);
            };
            out.push_str(&source[i..end]);
            i = end;
            prev_is_ident_char = true;
            interp_state = match interp_state {
                InterpState::InTraceBracket { .. } | InterpState::InArgGroup { .. } => interp_state,
                InterpState::PendingArgs { remaining, .. } => InterpState::PendingArgs {
                    remaining,
                    in_dotted_ident: true,
                },
                _ => InterpState::None,
            };
            continue;
        }

        // Char literal `'c'` / `'\...'` (never starts immediately after an identifier char).
        if ch == '\'' && !prev_is_ident_char {
            if let Some(len) = match_lean_char_literal(rest) {
                out.push('\'');
                push_slice(&mut out, &rest[1..len - 1], mask_strings, char_width_spaces);
                out.push('\'');
                i += len;
                prev_is_ident_char = false;
                if !matches!(
                    interp_state,
                    InterpState::InTraceBracket { .. } | InterpState::InArgGroup { .. }
                ) {
                    interp_state = InterpState::None;
                }
                continue;
            }
        }

        // Raw string literal `r#*"..."#*` (never starts immediately after an identifier char).
        if ch == 'r' && !prev_is_ident_char {
            if let Some(raw_res) = match_lean_raw_string(rest) {
                let (hashes, close_quote, close_end) = raw_res?;
                if !mask_strings {
                    out.push_str(&rest[..close_end]);
                } else {
                    for _ in 0..=hashes {
                        out.push(' ');
                    }
                    out.push('"');
                    let content_start = 1 + hashes + 1;
                    push_slice(
                        &mut out,
                        &rest[content_start..close_quote],
                        true,
                        char_width_spaces,
                    );
                    out.push('"');
                    for _ in 0..hashes {
                        out.push(' ');
                    }
                }
                i += close_end;
                prev_is_ident_char = false;
                if !matches!(
                    interp_state,
                    InterpState::InTraceBracket { .. } | InterpState::InArgGroup { .. }
                ) {
                    interp_state = InterpState::None;
                }
                continue;
            }
        }

        // Plain or interpolated double-quoted string literal `"..."`.
        if ch == '"' {
            if interp_state == InterpState::Ready {
                out.push('"');
                i += 1;
                modes.push(LexMode::InterpString);
                prev_is_ident_char = false;
                interp_state = InterpState::None;
                continue;
            }
            out.push('"');
            i += 1;
            let mut closed = false;
            while i < source.len() {
                let c = source[i..].chars().next().unwrap();
                match c {
                    '\\' => {
                        push_slice(&mut out, "\\", mask_strings, char_width_spaces);
                        i += 1;
                        let Some(esc) = source[i..].chars().next() else {
                            return Err(LeanScanError::UnclosedString);
                        };
                        let esc_len = esc.len_utf8();
                        push_slice(
                            &mut out,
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
                            push_masked_char(&mut out, c, char_width_spaces);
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
            prev_is_ident_char = false;
            if !matches!(
                interp_state,
                InterpState::InTraceBracket { .. } | InterpState::InArgGroup { .. }
            ) {
                interp_state = InterpState::None;
            }
            continue;
        }

        // Braces inside interpolated string expression `{ ... }`.
        if let Some(LexMode::InterpExpr { brace_depth }) = modes.last_mut() {
            if ch == '{' {
                *brace_depth += 1;
                out.push('{');
                i += 1;
                prev_is_ident_char = false;
                if !matches!(
                    interp_state,
                    InterpState::InTraceBracket { .. } | InterpState::InArgGroup { .. }
                ) {
                    interp_state = InterpState::None;
                }
                continue;
            }
            if ch == '}' {
                out.push('}');
                i += 1;
                if *brace_depth == 0 {
                    modes.pop();
                    interp_state = InterpState::None;
                } else {
                    *brace_depth -= 1;
                    if !matches!(
                        interp_state,
                        InterpState::InTraceBracket { .. } | InterpState::InArgGroup { .. }
                    ) {
                        interp_state = InterpState::None;
                    }
                }
                prev_is_ident_char = false;
                continue;
            }
        }

        if ch.is_whitespace() {
            out.push(ch);
            i += ch.len_utf8();
            prev_is_ident_char = false;
            if let InterpState::PendingArgs {
                remaining,
                in_dotted_ident: true,
            } = interp_state
            {
                interp_state = finish_pending_arg(remaining);
            }
            continue;
        }

        if ch.is_alphabetic() || ch == '_' {
            let start = i;
            i += ch.len_utf8();
            while let Some(next_ch) = source[i..].chars().next() {
                if is_ident_continue(next_ch) {
                    i += next_ch.len_utf8();
                } else {
                    break;
                }
            }
            let ident = &source[start..i];
            out.push_str(ident);
            prev_is_ident_char = true;
            interp_state = match interp_state {
                InterpState::InTraceBracket { .. } | InterpState::InArgGroup { .. } => interp_state,
                InterpState::PendingArgs { remaining, .. } => InterpState::PendingArgs {
                    remaining,
                    in_dotted_ident: true,
                },
                _ => interp_state_for_ident(ident),
            };
            continue;
        }

        out.push(ch);
        i += ch.len_utf8();
        prev_is_ident_char = is_ident_continue(ch);
        interp_state = match interp_state {
            InterpState::ExpectTraceBracket if ch == '[' => {
                InterpState::InTraceBracket { depth: 1 }
            }
            InterpState::InTraceBracket { depth } if ch == '[' => {
                InterpState::InTraceBracket { depth: depth + 1 }
            }
            InterpState::InTraceBracket { depth } if ch == ']' => {
                if depth <= 1 {
                    InterpState::Ready
                } else {
                    InterpState::InTraceBracket { depth: depth - 1 }
                }
            }
            InterpState::InTraceBracket { .. } => interp_state,
            InterpState::PendingArgs {
                remaining,
                in_dotted_ident: true,
            } if ch == '.' => InterpState::PendingArgs {
                remaining,
                in_dotted_ident: true,
            },
            InterpState::PendingArgs {
                remaining,
                in_dotted_ident: false,
            } if matches!(ch, '(' | '[') => InterpState::InArgGroup {
                remaining,
                open: ch,
                close: if ch == '(' { ')' } else { ']' },
                depth: 1,
            },
            InterpState::PendingArgs {
                remaining,
                in_dotted_ident: true,
            } if ch == '[' => InterpState::InArgGroup {
                remaining,
                open: '[',
                close: ']',
                depth: 1,
            },
            InterpState::InArgGroup {
                remaining,
                open,
                close,
                depth,
            } if ch == open => InterpState::InArgGroup {
                remaining,
                open,
                close,
                depth: depth + 1,
            },
            InterpState::InArgGroup {
                remaining,
                open,
                close,
                depth,
            } if ch == close => {
                if depth <= 1 {
                    finish_pending_arg(remaining)
                } else {
                    InterpState::InArgGroup {
                        remaining,
                        open,
                        close,
                        depth: depth - 1,
                    }
                }
            }
            InterpState::InArgGroup { .. } => interp_state,
            _ => InterpState::None,
        };
    }

    if modes.len() > 1 {
        return Err(LeanScanError::UnclosedString);
    }
    Ok(out)
}

/// Mask Lean `-- ...` line comments and nested `/- ... -/` block comments with ASCII spaces,
/// preserving exact UTF-8 byte offsets, newlines, and string/char/guillemet literals.
pub fn visible_lean_source(source: &str) -> Result<String, DomainError> {
    scan_lean_source(source, false, false).map_err(LeanScanError::into_skeleton_error)
}

/// Mask Lean comments and string/raw-string/char literal interiors while preserving
/// exact UTF-8 byte offsets (used by `expand_skeleton` and `contains_placeholder_token`).
pub(super) fn mask_lean_comments_and_strings_bytes(source: &str) -> Result<String, DomainError> {
    scan_lean_source(source, true, false).map_err(LeanScanError::into_skeleton_error)
}

/// Mask Lean comments (`-- ...`, nested `/- ... -/`) AND string/raw-string/char literal
/// interiors with 1 ASCII space per Unicode scalar character (preserving `\n` and exact
/// Lean 4 character column offsets) for static-guard analysis.
pub fn mask_lean_comments_and_strings(source: &str) -> Result<String, DomainError> {
    scan_lean_source(source, true, true).map_err(LeanScanError::into_skeleton_error)
}

/// Detect unregistered placeholder tokens (`sorry`, `admit`, `sorryAx`) outside
/// Lean comments and string/char literals, while also checking guillemet-quoted
/// identifiers (`«sorry»`, `«admit»`, `«sorryAx»`).
pub fn contains_placeholder_token(source: &str) -> Result<bool, DomainError> {
    let masked = mask_lean_comments_and_strings_bytes(source)?;
    let mut pos = 0;
    while pos < masked.len() {
        let rest = &masked[pos..];
        if let Some(after_open) = rest.strip_prefix('«') {
            let Some(rel_close) = after_open.find('»') else {
                return Err(DomainError::BadRequest(
                    "unclosed quoted identifier in skeleton".into(),
                ));
            };
            let quoted = &after_open[..rel_close];
            if matches!(quoted, "sorry" | "admit" | "sorryAx") {
                return Ok(true);
            }
            pos += '«'.len_utf8() + rel_close + '»'.len_utf8();
            continue;
        }
        let next_guil = rest.find('«').unwrap_or(rest.len());
        let chunk = &rest[..next_guil];
        if chunk
            .split(|c: char| !is_ident_continue(c))
            .any(|tok| matches!(tok, "sorry" | "admit" | "sorryAx"))
        {
            return Ok(true);
        }
        pos += next_guil;
    }
    Ok(false)
}
