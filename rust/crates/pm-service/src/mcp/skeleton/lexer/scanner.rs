use super::interpolation::{
    finish_pending_arg, interp_state_after_symbol, interp_state_for_ident, InterpState,
};
use super::literals::{
    match_lean_char_literal, match_lean_raw_string, push_masked_char, push_slice, scan_plain_string,
};
use super::{is_ident_continue, LeanScanError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexMode {
    Normal,
    StrictInterpString,
    AmbiguousInterpString,
    InterpExpr { brace_depth: usize },
}

pub(in super::super) fn scan_lean_source(
    source: &str,
    mask_strings: bool,
    char_width_spaces: bool,
) -> Result<String, LeanScanError> {
    let mut out = String::with_capacity(source.len());
    let mut modes = vec![LexMode::Normal];
    let mut i = 0usize;
    let mut prev_is_ident_char = false;
    let mut prev_was_dot = false;
    let mut interp_state = InterpState::None;

    while i < source.len() {
        let current_mode = *modes.last().expect("lexer mode stack non-empty");
        if matches!(
            current_mode,
            LexMode::StrictInterpString | LexMode::AmbiguousInterpString
        ) {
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
                    prev_was_dot = false;
                    interp_state = InterpState::None;
                }
                '{' => {
                    if current_mode == LexMode::AmbiguousInterpString {
                        return Err(LeanScanError::ForbiddenAmbiguousInterpolation);
                    }
                    out.push('{');
                    i += 1;
                    modes.push(LexMode::InterpExpr { brace_depth: 0 });
                    prev_is_ident_char = false;
                    prev_was_dot = false;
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
            prev_was_dot = false;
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
            prev_was_dot = false;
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
            prev_was_dot = false;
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
                prev_was_dot = false;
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
                prev_was_dot = false;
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
            if interp_state == InterpState::StrictReady {
                out.push('"');
                i += 1;
                modes.push(LexMode::StrictInterpString);
                prev_is_ident_char = false;
                prev_was_dot = false;
                interp_state = InterpState::None;
                continue;
            }
            if interp_state == InterpState::AmbiguousReady {
                out.push('"');
                i += 1;
                modes.push(LexMode::AmbiguousInterpString);
                prev_is_ident_char = false;
                prev_was_dot = false;
                interp_state = InterpState::None;
                continue;
            }
            i = scan_plain_string(source, i, &mut out, mask_strings, char_width_spaces)?;
            prev_is_ident_char = false;
            prev_was_dot = false;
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
                prev_was_dot = false;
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
                prev_was_dot = false;
                continue;
            }
        }

        if ch.is_whitespace() {
            out.push(ch);
            i += ch.len_utf8();
            prev_is_ident_char = false;
            prev_was_dot = false;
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
            let preceded_by_dot = prev_was_dot;
            out.push_str(ident);
            prev_is_ident_char = true;
            prev_was_dot = false;
            interp_state = match interp_state {
                InterpState::InTraceBracket { .. } | InterpState::InArgGroup { .. } => interp_state,
                InterpState::PendingArgs { remaining, .. } => InterpState::PendingArgs {
                    remaining,
                    in_dotted_ident: true,
                },
                _ => interp_state_for_ident(ident, preceded_by_dot),
            };
            continue;
        }

        out.push(ch);
        i += ch.len_utf8();
        prev_is_ident_char = is_ident_continue(ch);
        prev_was_dot = ch == '.';
        interp_state = interp_state_after_symbol(interp_state, ch);
    }

    if modes.len() > 1 {
        return Err(LeanScanError::UnclosedString);
    }
    Ok(out)
}
