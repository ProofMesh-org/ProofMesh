use super::{parse_scope_segments, Token};
use pm_domain::DomainError;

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
pub(super) fn check_common_token_guards(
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

pub(super) fn has_reserved_proofmesh_segment(segments: &[String]) -> bool {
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

/// Reject control chars (other than `\t`, `\r`, `\n`), NUL bytes, and
/// invisible / bidi-override Unicode characters aligned with
/// `ProofMesh-Verifier`'s `pm-executor::guard`.
pub(super) fn check_multi_file_raw_chars(code: &str, name: &str) -> Result<(), DomainError> {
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
pub(super) fn check_multi_file_visible_patterns(
    visible: &str,
    name: &str,
) -> Result<(), DomainError> {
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

pub(super) fn check_multi_file_token(word: &str, name: &str) -> Result<(), DomainError> {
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
pub(super) fn is_in_local_or_scoped_attr(tokens: &[Token<'_>], idx: usize) -> bool {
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
pub(super) fn check_multi_file_attributes(
    tokens: &[Token<'_>],
    name: &str,
) -> Result<(), DomainError> {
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
