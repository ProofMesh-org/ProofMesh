mod arguments;
mod commands;
mod guards;
mod tokens;

use super::lexer::{scan_lean_source, LeanScanError};
use super::{line_indent_at, MAX_PROOF_BYTES, MAX_SCOPE_FRAMES};
use arguments::{
    classify_optional_scope_arg, is_scope_keyword, parse_scope_segments,
    token_in_scope_arg_position, OptionalScopeArg,
};
use commands::{
    has_same_line_trailing_token, is_allowed_instance, is_allowed_multi_file_noncomputable_section,
    is_allowed_multi_file_set_option,
};
use guards::{
    check_common_token_guards, check_multi_file_attributes, check_multi_file_raw_chars,
    check_multi_file_token, check_multi_file_visible_patterns, has_reserved_proofmesh_segment,
    is_in_local_or_scoped_attr,
};
use pm_domain::DomainError;
pub(crate) use tokens::visible_token_texts;
use tokens::{tokenize_visible, Token};

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopeFrame {
    Namespace(String),
    Section(Option<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeMode {
    SingleFile,
    MultiFile,
}

const MAX_MULTI_FILE_FRAGMENT_BYTES: usize = 4 * 1024 * 1024;

/// Validate a member-supplied Lean fragment (`proof_body`, `helpers`, `glue_proof`,
/// `shared_prelude`, `child.statement`) for size, comment/literal balance,
/// comment-only emptiness, reserved ProofMesh/executor identifiers, dotted/guillemet
/// frame-stack block scoping aligned with `pm-executor/src/scope.rs`, and forbidden
/// modifiers (`private`, `protected`, `mutual`, `export`, standalone `scoped`,
/// non-standalone global `instance`).
pub fn check_scoped_fragment(code: &str, name: &str, allow_empty: bool) -> Result<(), DomainError> {
    check_fragment_with_limit(
        code,
        name,
        allow_empty,
        ScopeMode::SingleFile,
        MAX_PROOF_BYTES,
    )
}

/// Validate a stored Lean fragment rendered into its own isolated multi-file
/// Lake module (`ProofMeshTask/Node_n<seq>.lean`). Preserves balanced
/// comment/string/scope framing, reserved identifier isolation, and meta-exec
/// / FFI / global-syntax guards while allowing file-local `private` / `protected`
/// / `mutual` / `scoped` / `local instance` / `scoped instance` constructs.
pub fn check_multi_file_fragment(
    code: &str,
    name: &str,
    allow_empty: bool,
) -> Result<(), DomainError> {
    check_fragment_with_limit(
        code,
        name,
        allow_empty,
        ScopeMode::MultiFile,
        MAX_MULTI_FILE_FRAGMENT_BYTES,
    )
}

/// Validate a single-file fragment submitted through the PMEV grayscale channel
/// (`verifier_channel == "pmev"`), allowing up to `8 MiB` (`8,388,608 B`) under
/// isolated module scope guards.
pub fn check_pmev_single_file_fragment(
    code: &str,
    name: &str,
    allow_empty: bool,
) -> Result<(), DomainError> {
    check_fragment_with_limit(
        code,
        name,
        allow_empty,
        ScopeMode::MultiFile,
        pm_domain::MAX_PMEV_SINGLE_FILE_BYTES,
    )
}

fn check_fragment_with_limit(
    code: &str,
    name: &str,
    allow_empty: bool,
    mode: ScopeMode,
    max_bytes: usize,
) -> Result<(), DomainError> {
    if code.len() > max_bytes {
        return Err(DomainError::BadRequest(format!(
            "{name} exceeds maximum size of {max_bytes} bytes"
        )));
    }
    if !allow_empty && code.trim().is_empty() {
        return Err(DomainError::BadRequest(format!(
            "{name} must be a non-empty string"
        )));
    }
    if code.is_empty() {
        return Ok(());
    }
    if mode == ScopeMode::MultiFile {
        check_multi_file_raw_chars(code, name)?;
    }

    let visible = scan_lean_source(code, true, true)
        .map_err(|err| LeanScanError::into_fragment_error(err, name))?;
    if !allow_empty && visible.trim().is_empty() {
        return Err(DomainError::BadRequest(format!(
            "{name}: fragment must not be comment-only"
        )));
    }
    if mode == ScopeMode::MultiFile {
        check_multi_file_visible_patterns(&visible, name)?;
    }
    if [
        "ProofMeshHelpers",
        "ProofMesh.Node_",
        "ProofMesh.Contract",
        "ProofMesh.Audit",
        "ProofMeshTask",
        "PmClosureShared",
        "proofMeshFrozenType",
        "proofMeshRootFrozenContract",
        "proofMeshAuditFrozenContract",
        "proofMeshFrozenContract",
        "proofMeshAuditCheckedTarget",
    ]
    .iter()
    .any(|reserved| visible.contains(reserved))
    {
        return Err(DomainError::BadRequest(format!(
            "{name}: reserved ProofMesh identifier in fragment"
        )));
    }

    let tokens = tokenize_visible(&visible);
    if mode == ScopeMode::MultiFile {
        check_multi_file_attributes(&tokens, name)?;
    }
    let mut stack: Vec<ScopeFrame> = Vec::new();
    let mut previous: Option<Token<'_>> = None;
    let mut i = 0;

    while i < tokens.len() {
        let token = tokens[i];
        let word = token.text;
        let same_line_after_prev =
            previous.is_some_and(|prev| !visible[prev.end..token.start].contains('\n'));

        check_common_token_guards(word, previous.map(|prev| prev.text), name)?;

        match mode {
            ScopeMode::SingleFile => {
                if matches!(word, "private" | "protected" | "mutual" | "export") {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: `{word}` is forbidden under external Lean verification"
                    )));
                }
                if word == "scoped"
                    && !(same_line_after_prev && previous.is_some_and(|prev| prev.text == "open"))
                {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: only `open scoped` is allowed, not standalone `scoped`"
                    )));
                }
                if word == "instance" && !is_allowed_instance(&visible, &tokens, i, false) {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: only standalone `local instance` is allowed, not global `instance`"
                    )));
                }
            }
            ScopeMode::MultiFile => {
                check_multi_file_token(word, name)?;
                if word == "set_option" && !is_allowed_multi_file_set_option(&visible, &tokens, i) {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: only scoped `set_option maxHeartbeats <1..=4000000> in` is allowed in multi-file Lake modules"
                    )));
                }
                if word == "instance"
                    && !is_allowed_instance(&visible, &tokens, i, true)
                    && !is_in_local_or_scoped_attr(&tokens, i)
                {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: only standalone `local instance` or `scoped instance` is allowed in multi-file Lake modules, not global `instance`"
                    )));
                }
            }
        }

        if matches!(word, "namespace" | "section") {
            let indented_under_modifier = word == "section"
                && previous.is_some_and(|prev| {
                    matches!(prev.text, "noncomputable" | "public")
                        && line_indent_at(&visible, token.start)
                            > line_indent_at(&visible, prev.start)
                });
            let allowed_multi_file_noncomputable_section = mode == ScopeMode::MultiFile
                && is_allowed_multi_file_noncomputable_section(&visible, &tokens, i);
            if !allowed_multi_file_noncomputable_section
                && (same_line_after_prev || indented_under_modifier)
            {
                return Err(DomainError::BadRequest(format!(
                    "{name}: `{word}` must start a command line in fragment"
                )));
            }

            if word == "namespace" {
                let Some(&next) = tokens.get(i + 1).filter(|next| {
                    token_in_scope_arg_position(&visible, token.start, token.end, **next)
                }) else {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: missing namespace name in fragment"
                    )));
                };
                if has_same_line_trailing_token(&visible, &tokens, i + 1) {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: trailing tokens after `namespace` header in fragment"
                    )));
                }
                if is_scope_keyword(next.text) {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: invalid namespace name in fragment"
                    )));
                }
                let segments = parse_scope_segments(next.text).map_err(|()| {
                    DomainError::BadRequest(format!("{name}: invalid namespace name in fragment"))
                })?;
                if has_reserved_proofmesh_segment(&segments) {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: reserved ProofMesh identifier in fragment"
                    )));
                }
                if stack.len() + segments.len() > MAX_SCOPE_FRAMES {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: scope nesting depth exceeds maximum"
                    )));
                }
                for seg in segments {
                    stack.push(ScopeFrame::Namespace(seg));
                }
                previous = Some(next);
                i += 2;
                continue;
            }

            let scope_cmd_start = if allowed_multi_file_noncomputable_section {
                tokens[i - 1].start
            } else {
                token.start
            };
            let next_arg = tokens.get(i + 1).copied().filter(|next| {
                token_in_scope_arg_position(&visible, scope_cmd_start, token.end, *next)
            });
            if let Some(next) = next_arg {
                match classify_optional_scope_arg(next) {
                    OptionalScopeArg::Anonymous => {
                        if has_same_line_trailing_token(&visible, &tokens, i) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: trailing tokens after `section` header in fragment"
                            )));
                        }
                        if stack.len() >= MAX_SCOPE_FRAMES {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: scope nesting depth exceeds maximum"
                            )));
                        }
                        stack.push(ScopeFrame::Section(None));
                    }
                    OptionalScopeArg::Malformed => {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: invalid section name in fragment"
                        )));
                    }
                    OptionalScopeArg::Named(segments) => {
                        if has_same_line_trailing_token(&visible, &tokens, i + 1) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: trailing tokens after `section` header in fragment"
                            )));
                        }
                        if has_reserved_proofmesh_segment(&segments) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: reserved ProofMesh identifier in fragment"
                            )));
                        }
                        if stack.len() + segments.len() > MAX_SCOPE_FRAMES {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: scope nesting depth exceeds maximum"
                            )));
                        }
                        for seg in segments {
                            stack.push(ScopeFrame::Section(Some(seg)));
                        }
                        previous = Some(next);
                        i += 2;
                        continue;
                    }
                }
            } else {
                if stack.len() >= MAX_SCOPE_FRAMES {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: scope nesting depth exceeds maximum"
                    )));
                }
                stack.push(ScopeFrame::Section(None));
            }
        } else if word == "end" {
            if same_line_after_prev {
                return Err(DomainError::BadRequest(format!(
                    "{name}: `end` must start a command line in fragment"
                )));
            }
            let next_arg = tokens.get(i + 1).copied().filter(|next| {
                token_in_scope_arg_position(&visible, token.start, token.end, *next)
            });
            if let Some(next) = next_arg {
                match classify_optional_scope_arg(next) {
                    OptionalScopeArg::Anonymous => {
                        if has_same_line_trailing_token(&visible, &tokens, i) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: trailing tokens after `end` in fragment"
                            )));
                        }
                        if stack.pop().is_none() {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: unbalanced 'end' escapes enclosing scope"
                            )));
                        }
                    }
                    OptionalScopeArg::Malformed => {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: invalid 'end' scope name in fragment"
                        )));
                    }
                    OptionalScopeArg::Named(segments) => {
                        if has_same_line_trailing_token(&visible, &tokens, i + 1) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: trailing tokens after `end` in fragment"
                            )));
                        }
                        if has_reserved_proofmesh_segment(&segments) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: reserved ProofMesh identifier in fragment"
                            )));
                        }
                        if segments.len() > stack.len() {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: unbalanced 'end' escapes enclosing scope"
                            )));
                        }
                        for seg in segments.iter().rev() {
                            match stack.pop() {
                                Some(ScopeFrame::Namespace(open))
                                | Some(ScopeFrame::Section(Some(open)))
                                    if open == *seg => {}
                                _ => {
                                    return Err(DomainError::BadRequest(format!(
                                        "{name}: mismatched 'end' scope name in fragment"
                                    )));
                                }
                            }
                        }
                        previous = Some(next);
                        i += 2;
                        continue;
                    }
                }
            } else if stack.pop().is_none() {
                return Err(DomainError::BadRequest(format!(
                    "{name}: unbalanced 'end' escapes enclosing scope"
                )));
            }
        }

        previous = Some(token);
        i += 1;
    }

    if !stack.is_empty() {
        return Err(DomainError::BadRequest(format!(
            "{name}: unclosed section/namespace block in fragment"
        )));
    }
    Ok(())
}
