use super::super::DECL_KEYWORDS;
use super::Token;

/// Check that `tokens[idx]` (`"instance"`) is a standalone `local instance`
/// (or in `MultiFile` mode, `local instance` / `scoped instance`) header on its
/// line with optional `noncomputable` and no trailing declaration keywords on
/// the same line, aligned with `pm-executor/src/scope.rs`.
pub(super) fn is_allowed_instance(
    visible: &str,
    tokens: &[Token<'_>],
    idx: usize,
    allow_scoped: bool,
) -> bool {
    let mut line_start = idx;
    while line_start > 0
        && !visible[tokens[line_start - 1].end..tokens[line_start].start].contains('\n')
    {
        line_start -= 1;
    }
    let mut line_end = idx + 1;
    while line_end < tokens.len()
        && !visible[tokens[line_end - 1].end..tokens[line_end].start].contains('\n')
    {
        line_end += 1;
    }
    let line_tokens = &tokens[line_start..line_end];
    let idx_in_line = idx - line_start;
    let is_locality = |tok: Option<&str>| match tok {
        Some("local") => true,
        Some("scoped") => allow_scoped,
        _ => false,
    };
    let allowed_head = if is_locality(line_tokens.first().map(|t| t.text))
        && line_tokens.get(1).map(|t| t.text) == Some("instance")
    {
        Some(1)
    } else if (is_locality(line_tokens.first().map(|t| t.text))
        && line_tokens.get(1).map(|t| t.text) == Some("noncomputable")
        && line_tokens.get(2).map(|t| t.text) == Some("instance"))
        || (line_tokens.first().map(|t| t.text) == Some("noncomputable")
            && is_locality(line_tokens.get(1).map(|t| t.text))
            && line_tokens.get(2).map(|t| t.text) == Some("instance"))
    {
        Some(2)
    } else {
        None
    };
    allowed_head == Some(idx_in_line)
        && !line_tokens[idx_in_line + 1..]
            .iter()
            .any(|t| DECL_KEYWORDS.contains(&t.text))
}

/// Allow strictly scoped `set_option maxHeartbeats <1..=4_000_000> in` in
/// multi-file modules (used by `auto_close` proof candidates) while rejecting
/// unscoped options, `maxHeartbeats 0` (unlimited), and compiler-bypass options
/// such as `debug.skipKernelTC`.
pub(super) fn is_allowed_multi_file_set_option(
    visible: &str,
    tokens: &[Token<'_>],
    idx: usize,
) -> bool {
    let (Some(opt_name), Some(opt_val), Some(in_kw)) = (
        tokens.get(idx + 1),
        tokens.get(idx + 2),
        tokens.get(idx + 3),
    ) else {
        return false;
    };
    if opt_name.text != "maxHeartbeats" || in_kw.text != "in" {
        return false;
    }
    if visible[tokens[idx].end..in_kw.start].contains('\n') {
        return false;
    }
    opt_val
        .text
        .parse::<u64>()
        .is_ok_and(|n| (1..=4_000_000).contains(&n))
}

/// Check that `tokens[idx]` (`"section"`) is a standalone single-line
/// `noncomputable section [Name]` header in `ScopeMode::MultiFile`, where
/// `noncomputable` itself begins the command line with no preceding token on
/// the same line. Callers pass `tokens[idx - 1].start` as `cmd_start` to
/// `token_in_scope_arg_position` so Lean 4's `checkColGt` matches the start
/// column of `noncomputable`, while still enforcing balanced `end` framing,
/// reserved-segment checks, and trailing-token rejection.
pub(super) fn is_allowed_multi_file_noncomputable_section(
    visible: &str,
    tokens: &[Token<'_>],
    idx: usize,
) -> bool {
    if idx == 0 || tokens[idx].text != "section" {
        return false;
    }
    let prev = tokens[idx - 1];
    if prev.text != "noncomputable" {
        return false;
    }
    if visible[prev.end..tokens[idx].start].contains('\n') {
        return false;
    }
    if idx >= 2 && !visible[tokens[idx - 2].end..prev.start].contains('\n') {
        return false;
    }
    true
}

pub(super) fn has_same_line_trailing_token(
    visible: &str,
    tokens: &[Token<'_>],
    last_idx: usize,
) -> bool {
    tokens
        .get(last_idx + 1)
        .is_some_and(|after| !visible[tokens[last_idx].end..after.start].contains('\n'))
}
