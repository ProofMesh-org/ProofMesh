use super::super::{is_ident_continue, line_indent_at};
use super::Token;

pub(super) enum OptionalScopeArg {
    Anonymous,
    Named(Vec<String>),
    Malformed,
}

/// Keywords that can start a Lean command/modifier/term and therefore never act
/// as a bare (undotted) scope name following `namespace`, `section`, or `end`.
pub(super) fn is_scope_keyword(word: &str) -> bool {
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
pub(super) fn parse_scope_segments(raw: &str) -> Result<Vec<String>, ()> {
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

/// Lean 4's `namespace` / `section` / `end` commands parse an argument token on
/// the same line or on a subsequent line indented strictly past the command's
/// start column (`checkColGt`).
pub(super) fn token_in_scope_arg_position(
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

pub(super) fn classify_optional_scope_arg(token: Token<'_>) -> OptionalScopeArg {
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
