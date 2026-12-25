use super::lexer::{scan_lean_source, LeanScanError};
use super::{is_ident_continue, line_indent_at, MAX_PROOF_BYTES};
use pm_domain::DomainError;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopeFrame {
    Namespace(String),
    Section(Option<String>),
    Mutual,
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

enum OptionalScopeArg {
    Anonymous,
    Named(Vec<String>),
    Malformed,
}

/// Keywords that can start a Lean command/modifier/term and therefore never act
/// as a bare (undotted) scope name following `namespace`, `section`, or `end`.
fn is_scope_keyword(word: &str) -> bool {
    matches!(
        word,
        "_" | "abbrev"
            | "add_decl_doc"
            | "admit"
            | "alias"
            | "attribute"
            | "axiom"
            | "builtin_initialize"
            | "by"
            | "calc"
            | "class"
            | "coinductive"
            | "constant"
            | "declare_aesop_rule_sets"
            | "declare_syntax_cat"
            | "def"
            | "deriving"
            | "do"
            | "elab"
            | "elab_rules"
            | "else"
            | "end"
            | "example"
            | "exists"
            | "export"
            | "extending"
            | "false"
            | "first"
            | "for"
            | "forall"
            | "from"
            | "fun"
            | "gen_injective_theorems"
            | "have"
            | "hiding"
            | "if"
            | "import"
            | "in"
            | "include"
            | "inductive"
            | "infix"
            | "infixl"
            | "infixr"
            | "init_quot"
            | "initialize"
            | "instance"
            | "lemma"
            | "let"
            | "let_fun"
            | "local"
            | "macro"
            | "macro_rules"
            | "match"
            | "meta"
            | "module"
            | "mutual"
            | "namespace"
            | "nofun"
            | "nomatch"
            | "noncomputable"
            | "nonrec"
            | "notation"
            | "omit"
            | "opaque"
            | "open"
            | "partial"
            | "postfix"
            | "prefix"
            | "prelude"
            | "private"
            | "Prop"
            | "protected"
            | "public"
            | "rec"
            | "register_label_attr"
            | "register_option"
            | "register_simp_attr"
            | "renaming"
            | "repeat"
            | "return"
            | "run_cmd"
            | "run_meta"
            | "scoped"
            | "section"
            | "set_option"
            | "show"
            | "simps_projections"
            | "sorry"
            | "Sort"
            | "structure"
            | "suffices"
            | "syntax"
            | "then"
            | "theorem"
            | "true"
            | "try"
            | "Type"
            | "universe"
            | "universes"
            | "unsafe"
            | "using"
            | "variable"
            | "variables"
            | "where"
            | "with"
    )
}

/// `local` anywhere in the current command prefix scopes the instance
/// (`local instance`, `local noncomputable instance`, ...), mirroring
/// `proofmesh/guard.py::_instance_is_local_scoped`.
fn instance_is_local_scoped(visible: &str, token_start: usize) -> bool {
    let cut = visible[..token_start]
        .rfind([';', '\n'])
        .map(|idx| idx + 1)
        .unwrap_or(0);
    let prefix = &visible[cut..token_start];
    let mut start = 0;
    while let Some(rel) = prefix[start..].find("local") {
        let lo = start + rel;
        let hi = lo + "local".len();
        let before_ok = lo == 0
            || !prefix[..lo]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '\'');
        let after_ok = hi == prefix.len()
            || !prefix[hi..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '\'');
        if before_ok && after_ok {
            return true;
        }
        start = hi;
    }
    false
}

fn scan_guillemet(visible: &str, start: usize) -> Option<usize> {
    let open_len = '«'.len_utf8();
    let rest = &visible[start + open_len..];
    for (rel, ch) in rest.char_indices() {
        match ch {
            '»' => return Some(start + open_len + rel + '»'.len_utf8()),
            '\n' | '\r' | '"' | '«' => return None,
            _ => {}
        }
    }
    None
}

fn scan_ident_tail(visible: &str, mut pos: usize) -> usize {
    while let Some(next_ch) = visible[pos..].chars().next() {
        if next_ch == '«' {
            if let Some(end) = scan_guillemet(visible, pos) {
                pos = end;
            } else {
                break;
            }
        } else if next_ch.is_alphanumeric() || matches!(next_ch, '_' | '.' | '\'' | '!' | '?') {
            pos += next_ch.len_utf8();
        } else {
            break;
        }
    }
    pos
}

fn tokenize_visible(visible: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut pos = 0;
    while pos < visible.len() {
        let Some(ch) = visible[pos..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            pos += ch.len_utf8();
            continue;
        }
        let start = pos;
        if ch == '«' {
            if let Some(end) = scan_guillemet(visible, pos) {
                pos = scan_ident_tail(visible, end);
            } else {
                pos += ch.len_utf8();
            }
        } else if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '\'') {
            pos += ch.len_utf8();
            pos = scan_ident_tail(visible, pos);
        } else {
            pos += ch.len_utf8();
        }
        tokens.push(Token {
            start,
            end: pos,
            text: &visible[start..pos],
        });
    }
    tokens
}

fn is_valid_unquoted_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "_" {
        return false;
    }
    let mut chars = seg.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
        && chars.all(is_ident_continue)
}

/// Split a Lean dotted scope identifier (`A.B.C`, `A.«B.C».D`, etc.) into its
/// ordered scope segments. Rejects empty, leading/trailing/consecutive dots,
/// `_`, numeric-leading segments, and malformed guillemets.
fn parse_scope_segments(raw: &str) -> Result<Vec<String>, ()> {
    if raw.is_empty() {
        return Err(());
    }
    let mut segments = Vec::new();
    let mut pos = 0;
    loop {
        if pos >= raw.len() {
            return Err(());
        }
        if raw[pos..].starts_with('«') {
            let after_open = pos + '«'.len_utf8();
            let Some(rel_close) = raw[after_open..].find('»') else {
                return Err(());
            };
            let inner = &raw[after_open..after_open + rel_close];
            if inner.is_empty() || inner.contains('«') || inner.contains('\n') {
                return Err(());
            }
            segments.push(inner.to_owned());
            pos = after_open + rel_close + '»'.len_utf8();
        } else {
            let seg_end = raw[pos..].find('.').map_or(raw.len(), |rel| pos + rel);
            let seg = &raw[pos..seg_end];
            if !is_valid_unquoted_segment(seg) {
                return Err(());
            }
            segments.push(seg.to_owned());
            pos = seg_end;
        }
        if pos == raw.len() {
            break;
        }
        if raw.as_bytes()[pos] == b'.' {
            pos += 1;
        } else {
            return Err(());
        }
    }
    Ok(segments)
}

fn has_reserved_proofmesh_segment(segments: &[String]) -> bool {
    segments.iter().any(|seg| {
        seg == "ProofMesh"
            || seg.starts_with("ProofMesh.")
            || seg.ends_with(".ProofMesh")
            || seg.contains(".ProofMesh.")
    })
}

/// Lean 4's `namespace` / `section` / `end` commands parse an argument token on
/// the same line or on a subsequent line indented strictly past the command's
/// start column (`checkColGt`).
fn token_in_scope_arg_position(
    visible: &str,
    cmd_start: usize,
    cmd_end: usize,
    next: Token<'_>,
) -> bool {
    if !visible[cmd_end..next.start].contains('\n') {
        true
    } else {
        line_indent_at(visible, next.start) > line_indent_at(visible, cmd_start)
    }
}

fn classify_optional_scope_arg(token: Token<'_>) -> OptionalScopeArg {
    if is_scope_keyword(token.text) {
        return OptionalScopeArg::Anonymous;
    }
    let Some(first) = token.text.chars().next() else {
        return OptionalScopeArg::Anonymous;
    };
    if !(first.is_alphanumeric() || matches!(first, '_' | '.' | '\'' | '«')) {
        return OptionalScopeArg::Anonymous;
    }
    match parse_scope_segments(token.text) {
        Ok(segments) => OptionalScopeArg::Named(segments),
        Err(()) => OptionalScopeArg::Malformed,
    }
}

/// Validate a member-supplied Lean fragment (`proof_body`, `helpers`, `glue_proof`)
/// for size, comment balance, reserved ProofMesh identifiers, block scoping, and
/// forbidden global `export` / non-`local` `instance` declarations, matching
/// `proofmesh/guard.py::check_scoped_fragment` and `proofmesh/service.py::scoped_fragment`.
pub fn check_scoped_fragment(code: &str, name: &str, allow_empty: bool) -> Result<(), DomainError> {
    if code.len() > MAX_PROOF_BYTES {
        return Err(DomainError::BadRequest(format!(
            "{name} exceeds maximum size of {MAX_PROOF_BYTES} bytes"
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

    let visible = scan_lean_source(code, true, true)
        .map_err(|err| LeanScanError::into_fragment_error(err, name))?;
    if [
        "ProofMeshHelpers",
        "ProofMesh.Node_",
        "proofMeshRootFrozenContract",
    ]
    .iter()
    .any(|reserved| visible.contains(reserved))
    {
        return Err(DomainError::BadRequest(format!(
            "{name}: reserved ProofMesh identifier in fragment"
        )));
    }

    let tokens = tokenize_visible(&visible);
    let mut stack: Vec<ScopeFrame> = Vec::new();
    let mut previous: Option<Token<'_>> = None;
    let mut modifier_cmd_start: Option<usize> = None;
    let mut i = 0;

    while i < tokens.len() {
        let token = tokens[i];
        let word = token.text;
        let same_line_after_prev =
            previous.is_some_and(|prev| !visible[prev.end..token.start].contains('\n'));
        let cmd_start = if previous
            .is_some_and(|prev| matches!(prev.text, "noncomputable" | "public"))
        {
            if let Some(mod_start) = modifier_cmd_start {
                if same_line_after_prev
                    || line_indent_at(&visible, token.start) > line_indent_at(&visible, mod_start)
                {
                    mod_start
                } else {
                    token.start
                }
            } else {
                token.start
            }
        } else {
            token.start
        };

        if matches!(word, "namespace" | "section" | "mutual") {
            let allowed_prev = matches!(
                previous.map(|prev| prev.text),
                None | Some(";") | Some("noncomputable") | Some("public")
            );
            if !allowed_prev && same_line_after_prev {
                return Err(DomainError::BadRequest(format!(
                    "{name}: block opener must start a command in fragment"
                )));
            }

            if word == "namespace" {
                let Some(&next) = tokens.get(i + 1).filter(|next| {
                    token_in_scope_arg_position(&visible, cmd_start, token.end, **next)
                }) else {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: missing namespace name in fragment"
                    )));
                };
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
                for seg in segments {
                    stack.push(ScopeFrame::Namespace(seg));
                }
                previous = Some(next);
                modifier_cmd_start = None;
                i += 2;
                continue;
            }

            if word == "section" {
                let next_arg = tokens.get(i + 1).copied().filter(|next| {
                    token_in_scope_arg_position(&visible, cmd_start, token.end, *next)
                });
                if let Some(next) = next_arg {
                    match classify_optional_scope_arg(next) {
                        OptionalScopeArg::Anonymous => {
                            stack.push(ScopeFrame::Section(None));
                        }
                        OptionalScopeArg::Malformed => {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: invalid section name in fragment"
                            )));
                        }
                        OptionalScopeArg::Named(segments) => {
                            if has_reserved_proofmesh_segment(&segments) {
                                return Err(DomainError::BadRequest(format!(
                                    "{name}: reserved ProofMesh identifier in fragment"
                                )));
                            }
                            for seg in segments {
                                stack.push(ScopeFrame::Section(Some(seg)));
                            }
                            previous = Some(next);
                            modifier_cmd_start = None;
                            i += 2;
                            continue;
                        }
                    }
                } else {
                    stack.push(ScopeFrame::Section(None));
                }
            } else {
                stack.push(ScopeFrame::Mutual);
            }
        } else if word == "end" {
            let next_arg = tokens.get(i + 1).copied().filter(|next| {
                token_in_scope_arg_position(&visible, token.start, token.end, *next)
            });
            if let Some(next) = next_arg {
                match classify_optional_scope_arg(next) {
                    OptionalScopeArg::Anonymous => {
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
                        modifier_cmd_start = None;
                        i += 2;
                        continue;
                    }
                }
            } else if stack.pop().is_none() {
                return Err(DomainError::BadRequest(format!(
                    "{name}: unbalanced 'end' escapes enclosing scope"
                )));
            }
        } else if word == "export"
            || (word == "instance" && !instance_is_local_scoped(&visible, token.start))
        {
            return Err(DomainError::BadRequest(format!(
                "{name}: global instance or export in fragment"
            )));
        }

        modifier_cmd_start = if matches!(word, "noncomputable" | "public") {
            Some(cmd_start)
        } else {
            None
        };
        previous = Some(token);
        i += 1;
    }

    if !stack.is_empty() {
        return Err(DomainError::BadRequest(format!(
            "{name}: unclosed section/namespace/mutual block in fragment"
        )));
    }
    Ok(())
}
