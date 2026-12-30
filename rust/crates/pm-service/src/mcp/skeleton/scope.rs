use super::lexer::{scan_lean_source, LeanScanError};
use super::{is_ident_continue, line_indent_at, DECL_KEYWORDS, MAX_PROOF_BYTES, MAX_SCOPE_FRAMES};
use pm_domain::DomainError;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopeFrame {
    Namespace(String),
    Section(Option<String>),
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

/// Extract dot-separated, guillemet-unwrapped logical segments from a visible token.
fn extract_ident_segments(word: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(segments) = parse_scope_segments(word) {
        for seg in segments {
            for part in seg.split('.') {
                if !part.is_empty() {
                    out.push(part.to_owned());
                }
            }
        }
        return out;
    }
    for raw in word.split('.') {
        let trimmed = raw.trim_matches(['«', '»']);
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn is_pm_closure_node_segment(seg: &str) -> bool {
    seg.strip_prefix("PmClosureN")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_reserved_harness_segment(seg: &str) -> bool {
    matches!(
        seg,
        "ProofMeshHelpers"
            | "ProofMeshTask"
            | "PmClosureShared"
            | "proofMeshFrozenType"
            | "proofMeshRootFrozenContract"
            | "proofMeshAuditFrozenContract"
            | "proofMeshFrozenContract"
            | "proofMeshAuditCheckedTarget"
    ) || is_pm_closure_node_segment(seg)
}

fn is_forbidden_backtracking_macro_segment(seg: &str) -> bool {
    matches!(
        seg,
        "dbg_trace"
            | "println!"
            | "trace_goal"
            | "throwError"
            | "throwErrorAt"
            | "throwNamedError"
            | "throwNamedErrorAt"
            | "logNamedError"
            | "logNamedErrorAt"
            | "logNamedWarning"
            | "logNamedWarningAt"
            | "reportIssue!"
            | "reportDbgIssue!"
            | "reportEMatchIssue!"
    )
}

fn is_decl_head_keyword(word: &str) -> bool {
    matches!(
        word,
        "def"
            | "theorem"
            | "lemma"
            | "abbrev"
            | "structure"
            | "inductive"
            | "coinductive"
            | "class"
            | "opaque"
            | "axiom"
            | "constant"
            | "alias"
            | "instance"
            | "namespace"
            | "section"
            | "end"
    )
}

/// Reject `proofMeshExecutorExpectedType*` whether bare, dotted, or guillemet-quoted.
fn has_reserved_executor_segment(word: &str) -> bool {
    if word.starts_with("proofMeshExecutorExpectedType") {
        return true;
    }
    extract_ident_segments(word)
        .iter()
        .any(|seg| seg.starts_with("proofMeshExecutorExpectedType"))
}

/// Reject reserved ProofMesh harness identifiers (including guillemet-quoted forms
/// such as `ProofMesh.«Node_n1»` or `«proofMeshFrozenType»`) and backtracking-choice
/// debugging/metaprogramming macros on every token.
fn check_common_token_guards(
    word: &str,
    prev_word: Option<&str>,
    name: &str,
) -> Result<(), DomainError> {
    if has_reserved_executor_segment(word) {
        return Err(DomainError::BadRequest(format!(
            "{name}: reserved executor identifier `{word}` in fragment"
        )));
    }
    let segments = extract_ident_segments(word);
    for (idx, seg) in segments.iter().enumerate() {
        if is_reserved_harness_segment(seg) {
            return Err(DomainError::BadRequest(format!(
                "{name}: reserved ProofMesh identifier in fragment"
            )));
        }
        if seg == "ProofMesh" {
            let refers_to_shared = segments.get(idx + 1).map(String::as_str) == Some("Shared");
            let declares_into_shared = prev_word.is_some_and(is_decl_head_keyword);
            if !refers_to_shared || declares_into_shared {
                return Err(DomainError::BadRequest(format!(
                    "{name}: reserved ProofMesh identifier in fragment"
                )));
            }
        }
        if is_forbidden_backtracking_macro_segment(seg) {
            return Err(DomainError::BadRequest(format!(
                "{name}: `{seg}` is forbidden in fragment"
            )));
        }
    }
    Ok(())
}

/// Check that `tokens[idx]` (`"instance"`) is a standalone `local instance`
/// (or in `MultiFile` mode, `local instance` / `scoped instance`) header on its
/// line with optional `noncomputable` and no trailing declaration keywords on
/// the same line, aligned with `pm-executor/src/scope.rs`.
fn is_allowed_instance(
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
fn is_allowed_multi_file_set_option(visible: &str, tokens: &[Token<'_>], idx: usize) -> bool {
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
fn is_allowed_multi_file_noncomputable_section(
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

fn has_same_line_trailing_token(visible: &str, tokens: &[Token<'_>], last_idx: usize) -> bool {
    tokens
        .get(last_idx + 1)
        .is_some_and(|after| !visible[tokens[last_idx].end..after.start].contains('\n'))
}

fn scan_guillemet(visible: &str, start: usize) -> Option<usize> {
    let open_len = '«'.len_utf8();
    let rest = &visible[start + open_len..];
    for (rel, ch) in rest.char_indices() {
        match ch {
            '»' => return Some(start + open_len + rel + '»'.len_utf8()),
            '\n' | '\r' | '«' => return None,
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

pub(crate) fn visible_token_texts(visible: &str) -> impl Iterator<Item = &str> {
    tokenize_visible(visible)
        .into_iter()
        .map(|token| token.text)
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
        seg.split('.').any(|part| {
            part == "ProofMesh"
                || part == "ProofMeshHelpers"
                || part == "ProofMeshTask"
                || part == "PmClosureShared"
                || is_pm_closure_node_segment(part)
        })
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeMode {
    SingleFile,
    MultiFile,
}

const MAX_MULTI_FILE_FRAGMENT_BYTES: usize = 4 * 1024 * 1024;

/// Reject control chars (other than `\t`, `\r`, `\n`), NUL bytes, and
/// invisible / bidi-override Unicode characters aligned with
/// `ProofMesh-Verifier`'s `pm-executor::guard`.
fn check_multi_file_raw_chars(code: &str, name: &str) -> Result<(), DomainError> {
    if code.contains('\0') {
        return Err(DomainError::BadRequest(format!(
            "{name}: NUL byte is forbidden in multi-file Lake modules"
        )));
    }
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        if matches!(c, '\0'..='\x08' | '\x0b'..='\x1f' | '\x7f') {
            return Err(DomainError::BadRequest(format!(
                "{name}: control character is forbidden in multi-file Lake modules"
            )));
        }
        if matches!(
            c,
            '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{feff}'
        ) {
            return Err(DomainError::BadRequest(format!(
                "{name}: invisible or direction-changing character is forbidden in multi-file Lake modules"
            )));
        }
    }
    Ok(())
}

/// Check visible (comment- and string-stripped) multi-file Lean source against
/// `ProofMesh-Verifier` (`lean_guard.rs`) compile-time execution, macro/elab,
/// IO/system, `#cmd`, syntax-quotation, and unsoundness hooks while keeping
/// file-local `private`/`protected`/`mutual`/`scoped`/`local instance` compatible.
fn check_multi_file_visible_patterns(visible: &str, name: &str) -> Result<(), DomainError> {
    for pat in ["$(", "%[", "`("] {
        if visible.contains(pat) {
            return Err(DomainError::BadRequest(format!(
                "{name}: `{pat}` is forbidden in multi-file Lake modules"
            )));
        }
    }
    for (i, ch) in visible.char_indices() {
        let rest = &visible[i..];
        if ch == '#' {
            let cmd = &rest[1..];
            let len = cmd
                .bytes()
                .take_while(|b| b.is_ascii_lowercase() || *b == b'_')
                .count();
            if len >= 3 {
                return Err(DomainError::BadRequest(format!(
                    "{name}: `#{}` command is forbidden in multi-file Lake modules",
                    &cmd[..len]
                )));
            }
        }
    }
    Ok(())
}

fn forbidden_multi_file_segment(seg: &str) -> Option<&'static str> {
    match seg {
        "export" => Some("export"),
        "import" => Some("import"),
        "prelude" => Some("prelude"),
        "builtin_initialize" => Some("builtin_initialize"),
        "initialize" => Some("initialize"),
        "run_cmd" => Some("run_cmd"),
        "run_tac" => Some("run_tac"),
        "run_elab" => Some("run_elab"),
        "run_meta" => Some("run_meta"),
        "by_elab" => Some("by_elab"),
        "implemented_by" => Some("implemented_by"),
        "extern" => Some("extern"),
        "unsafe" => Some("unsafe"),
        "syntax" => Some("syntax"),
        "notation" => Some("notation"),
        "infix" => Some("infix"),
        "infixl" => Some("infixl"),
        "infixr" => Some("infixr"),
        "prefix" => Some("prefix"),
        "postfix" => Some("postfix"),
        "attribute" => Some("attribute"),
        "axiom" => Some("axiom"),
        "constant" => Some("constant"),
        "csimp" => Some("csimp"),
        "default_instance" => Some("default_instance"),
        "app_unexpander" => Some("app_unexpander"),
        "delab" => Some("delab"),
        "RealWorld" => Some("RealWorld"),
        "BaseIO" => Some("BaseIO"),
        "IO" => Some("IO"),
        "EIO" => Some("EIO"),
        "Lean" => Some("Lean"),
        "System" => Some("System"),
        "Process" => Some("Process"),
        "FS" => Some("FS"),
        "Lake" => Some("Lake"),
        "Elab" => Some("Elab"),
        "Meta" => Some("Meta"),
        "include_str" => Some("include_str"),
        "simproc" => Some("simproc"),
        "polyrith" => Some("polyrith"),
        "bv_decide" => Some("bv_decide"),
        "ofReduce" => Some("ofReduce"),
        "reduceNat" => Some("reduceNat"),
        "reduceBool" => Some("reduceBool"),
        "lcProof" => Some("lcProof"),
        "lcUnreachable" => Some("lcUnreachable"),
        "compile_inductive" => Some("compile_inductive"),
        "unseal" => Some("unseal"),
        "add_aesop_rules" => Some("add_aesop_rules"),
        "add_decl_doc" => Some("add_decl_doc"),
        "binder_predicate" => Some("binder_predicate"),
        "unif_hint" => Some("unif_hint"),
        _ => {
            for prefix in ["elab", "macro", "builtin_", "register_", "declare_"] {
                if seg.starts_with(prefix) {
                    return Some(prefix);
                }
            }
            None
        }
    }
}

fn check_multi_file_token(word: &str, name: &str) -> Result<(), DomainError> {
    for seg in extract_ident_segments(word) {
        if let Some(hit) = forbidden_multi_file_segment(&seg) {
            return Err(DomainError::BadRequest(format!(
                "{name}: `{hit}` is forbidden in multi-file Lake modules"
            )));
        }
    }
    Ok(())
}

/// Return `true` when `tokens[idx]` (`"instance"`) is inside a `@[...]`
/// attribute list immediately preceded by `local` or `scoped`.
fn is_in_local_or_scoped_attr(tokens: &[Token<'_>], idx: usize) -> bool {
    if idx < 3 || !matches!(tokens[idx - 1].text, "local" | "scoped") {
        return false;
    }
    let mut depth = 0usize;
    let mut j = idx - 2;
    loop {
        let text = tokens[j].text;
        if text == "]" {
            depth += 1;
        } else if text == "[" {
            if depth == 0 {
                return j > 0 && tokens[j - 1].text == "@";
            }
            depth -= 1;
        }
        if j == 0 {
            return false;
        }
        j -= 1;
    }
}

/// Reject dangerous `@[...]` attribute entries (`init`, `coe`, `tactic`,
/// `command_elab`, `term_elab`, non-local/non-scoped `instance`, etc.) in
/// multi-file modules while keeping `@[simp]` / `@[local simp]` / `@[local instance]`
/// intact.
fn check_multi_file_attributes(tokens: &[Token<'_>], name: &str) -> Result<(), DomainError> {
    let mut i = 0;
    while i + 1 < tokens.len() {
        if tokens[i].text == "@" && tokens[i + 1].text == "[" {
            let mut depth = 1usize;
            let mut j = i + 2;
            let mut prev_attr: Option<&str> = None;
            while j < tokens.len() && depth > 0 {
                let text = tokens[j].text;
                if text == "[" {
                    depth += 1;
                } else if text == "]" {
                    depth -= 1;
                } else if depth == 1 {
                    for seg in extract_ident_segments(text) {
                        if matches!(
                            seg.as_str(),
                            "init"
                                | "csimp"
                                | "extern"
                                | "implemented_by"
                                | "default_instance"
                                | "coe"
                                | "app_unexpander"
                                | "delab"
                                | "tactic"
                                | "command_elab"
                                | "term_elab"
                                | "macro"
                        ) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: attribute `@[{seg}]` is forbidden in multi-file Lake modules"
                            )));
                        }
                        if seg == "instance" && !matches!(prev_attr, Some("local" | "scoped")) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: global `@[instance]` is forbidden in multi-file Lake modules; use `local instance` or `scoped instance`"
                            )));
                        }
                    }
                    prev_attr = if text == "," { None } else { Some(text) };
                }
                j += 1;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    Ok(())
}

/// Validate a member-supplied Lean fragment (`proof_body`, `helpers`, `glue_proof`,
/// `shared_prelude`, `child.statement`) for size, comment/literal balance,
/// comment-only emptiness, reserved ProofMesh/executor identifiers, dotted/guillemet
/// frame-stack block scoping aligned with `pm-executor/src/scope.rs`, and forbidden
/// modifiers (`private`, `protected`, `mutual`, `export`, standalone `scoped`,
/// non-standalone global `instance`).
pub fn check_scoped_fragment(code: &str, name: &str, allow_empty: bool) -> Result<(), DomainError> {
    check_fragment_with_mode(code, name, allow_empty, ScopeMode::SingleFile)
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
    check_fragment_with_mode(code, name, allow_empty, ScopeMode::MultiFile)
}

fn check_fragment_with_mode(
    code: &str,
    name: &str,
    allow_empty: bool,
    mode: ScopeMode,
) -> Result<(), DomainError> {
    let max_bytes = match mode {
        ScopeMode::SingleFile => MAX_PROOF_BYTES,
        ScopeMode::MultiFile => MAX_MULTI_FILE_FRAGMENT_BYTES,
    };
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
