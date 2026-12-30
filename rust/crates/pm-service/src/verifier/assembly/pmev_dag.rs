//! Mode-M multi-file `lean4:dag-l2` auto-packager and Soundness Anchor
//! (`GRAYSCALE_CONTRACT v1` §2.1 & `PMEV docs/DAG_L2.md`).
//!
//! Eliminates human/AI packaging friction while preserving strict kernel
//! soundness:
//! 1. Normalizes `"path": "Foo/Bar.lean"` -> `"module_name": "Foo.Bar"`.
//! 2. Scans and strips top-of-file `import X` lines (preserving blank lines and
//!    non-`import` comments), routing manifest-internal modules into `deps` and
//!    authorized environment libraries into `imports` (defaulting to `["Init"]`
//!    when both `deps` and `imports` would otherwise be empty).
//! 3. Auto-infers `role` (`"definitions"` vs `"proof"`) when omitted and extracts
//!    single-line top-level `theorem <FullName> ...` headers (qualifying active
//!    `namespace` scopes!) when `signatures` is omitted.
//! 4. Enforces grayscale budgets: `1..=64` user modules, `<= 4 MiB` per module
//!    (`> 512 KiB` soft split advisory), `<= 16 MiB` total raw source, and
//!    `<= 2 MiB` total `definitions` source (`400 definitions_budget_exceeded`).
//! 5. Appends a Host-generated Soundness Anchor root module (`PmSeal.Anchor`)
//!    that binds the DAG root theorem directly to the claimed node's frozen
//!    `ctx.statement` (and `ctx.deps`), preventing a submitter from passing
//!    verification with an unrelated `theorem True` DAG.

use super::{
    check_multi_file_fragment, contains_placeholder_token, glue_child_proposition_type,
    import_permitted, indent_lines, leaf_imports, mask_lean_comments_and_strings,
    normalize_statement, parse_theorem_statement, proposition_term, sanitize_lean_binder,
    visible_lean_source,
};
use pm_domain::{
    DomainError, LeafVerificationContext, PmevDagManifest, PmevDagManifestModule, PmevDagRole,
    PmevRawModuleInput, DEFINITIONS_BUDGET_EXCEEDED_CODE, MAX_PMEV_DAG_MODULES,
    MAX_PMEV_DEFINITIONS_BUDGET_BYTES, MAX_PMEV_HOST_ANCHOR_HEADROOM_BYTES,
    MAX_PMEV_MODULE_SOURCE_BYTES, MAX_PMEV_TOTAL_SOURCE_BYTES, MAX_PMEV_WIRE_DAG_MODULES,
    MAX_PMEV_WIRE_TOTAL_SOURCE_BYTES, PMEV_MANIFEST_REJECTED_CODE, SOFT_PMEV_MODULE_SPLIT_BYTES,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};

/// Host-reserved root module name for the Soundness Anchor (`manifest.root`).
pub const SOUNDNESS_ANCHOR_MODULE: &str = "PmSeal.Anchor";
/// Host-reserved anchor theorem constant name.
pub const SOUNDNESS_ANCHOR_THEOREM: &str = "PmSeal.Anchor.goal";

const DAG_SCHEMA_VERSION: u32 = 1;
const KERNEL_AXIOMS: [&str; 3] = ["Classical.choice", "Quot.sound", "propext"];

/// Reserved library roots matching `pmev_scheduler::dag_l2::plan::RESERVED_ROOTS`
/// plus Host's `pmseal` / `pmanchor` namespace roots.
const RESERVED_ROOTS: &[&str] = &[
    "aesop",
    "all",
    "batteries",
    "cli",
    "conjectures",
    "importgraph",
    "init",
    "lake",
    "lean",
    "leansearchclient",
    "lib",
    "main",
    "mathlib",
    "new",
    "pmanchor",
    "pmseal",
    "plausible",
    "proofmesh",
    "proofwidgets",
    "qq",
    "researchsupport",
    "statements",
    "std",
];

/// Fully validated and packaged `lean4:dag-l2` bundle ready for zstd storage and
/// `POST /v1/enqueue-dag` dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagedPmevDag {
    pub manifest: PmevDagManifest,
    pub manifest_json: String,
    pub manifest_sha256: String,
    pub sources: BTreeMap<String, String>,
    pub effective_imports: BTreeSet<String>,
    pub root_module: String,
    pub user_root_module: String,
    pub user_module_count: usize,
    pub manifest_module_count: usize,
    pub raw_total_bytes: usize,
    pub definitions_bytes: usize,
    pub assembled_bytes: usize,
    pub split_hints: Vec<String>,
    pub modules_summary: Vec<Value>,
    pub settled_proof_body: String,
    pub settled_helpers: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_segment_lower(name: &str) -> String {
    name.split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn is_windows_device_segment(segment: &str) -> bool {
    let s = segment.to_ascii_lowercase();
    matches!(s.as_str(), "con" | "prn" | "aux" | "nul")
        || (s.len() == 4
            && (s.starts_with("com") || s.starts_with("lpt"))
            && s.ends_with(|c: char| c.is_ascii_digit()))
}

fn is_valid_module_identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.split('.').all(|seg| {
            let mut bytes = seg.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !is_windows_device_segment(seg)
        })
}

/// Converts `"GrayWork/LemmaA.lean"` (or `"./GrayWork\\LemmaA.lean"`) into `"GrayWork.LemmaA"`.
pub fn module_name_from_path(raw_path: &str) -> Result<String, DomainError> {
    let normalized = raw_path.trim().replace('\\', "/");
    let stripped = normalized
        .strip_prefix("./")
        .unwrap_or(&normalized)
        .trim_start_matches('/');
    if stripped.is_empty() || stripped.contains("..") {
        return Err(DomainError::BadRequest(format!(
            "invalid module path {raw_path:?}"
        )));
    }
    let without_ext = match stripped.rsplit_once('.') {
        Some((stem, "lean")) => stem,
        Some((_, ext)) if !ext.contains('/') => {
            return Err(DomainError::BadRequest(format!(
                "module path {raw_path:?} must use `.lean` extension"
            )));
        }
        _ => stripped,
    };
    let segments: Vec<&str> = without_ext.split('/').collect();
    if segments.is_empty() || segments.iter().any(|s| s.is_empty()) {
        return Err(DomainError::BadRequest(format!(
            "invalid module path {raw_path:?}"
        )));
    }
    let candidate = segments.join(".");
    if !is_valid_module_identifier(&candidate) {
        return Err(DomainError::BadRequest(format!(
            "invalid Lean module name {candidate:?} derived from path {raw_path:?}"
        )));
    }
    Ok(candidate)
}

fn resolve_module_name(input: &PmevRawModuleInput) -> Result<String, DomainError> {
    let from_name = input
        .module_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let from_path = input
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(module_name_from_path)
        .transpose()?;
    let resolved = match (from_name, from_path) {
        (Some(name), Some(derived)) => {
            if name != derived {
                return Err(DomainError::BadRequest(format!(
                    "module_name {name:?} does not match path-derived module name {derived:?}"
                )));
            }
            name
        }
        (Some(name), None) => name,
        (None, Some(derived)) => derived,
        (None, None) => {
            return Err(DomainError::BadRequest(
                "each module entry must specify `module_name` or `path`".into(),
            ));
        }
    };
    if !is_valid_module_identifier(&resolved) {
        return Err(DomainError::BadRequest(format!(
            "invalid Lean module name {resolved:?}"
        )));
    }
    let root = first_segment_lower(&resolved);
    if RESERVED_ROOTS.contains(&root.as_str()) {
        return Err(DomainError::BadRequest(format!(
            "module {resolved:?} uses reserved top-level root {root:?}"
        )));
    }
    Ok(resolved)
}

/// Exact whole-word `import` detector matching `pmev_scheduler::dag_l2::plan::contains_import`.
fn contains_whole_word_import(source: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    source.match_indices("import").any(|(start, found)| {
        !source[..start].ends_with(is_word) && !source[start + found.len()..].starts_with(is_word)
    })
}

fn check_raw_control_chars(code: &str, label: &str) -> Result<(), DomainError> {
    if code.contains('\0') {
        return Err(DomainError::BadRequest(format!(
            "{label}: NUL byte is forbidden"
        )));
    }
    for ch in code.chars() {
        if matches!(
            ch,
            '\x01'..='\x08'
                | '\x0b'..='\x0c'
                | '\x0e'..='\x1f'
                | '\x7f'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2069}'
                | '\u{feff}'
        ) {
            return Err(DomainError::BadRequest(format!(
                "{label}: forbidden control or bidi character in source"
            )));
        }
    }
    Ok(())
}

/// Strips inline `-- ...` and nested `/- ... -/` comments from a single `import` line.
fn strip_inline_comments_on_line(line: &str) -> Result<String, DomainError> {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut block_depth = 0usize;
    while i < bytes.len() {
        if block_depth == 0 && i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'-' {
            block_depth += 1;
            i += 2;
            continue;
        }
        if block_depth > 0 && i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'/' {
            block_depth -= 1;
            i += 2;
            continue;
        }
        if block_depth == 0 {
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        } else {
            let ch = line[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
    }
    if block_depth != 0 {
        return Err(DomainError::BadRequest(
            "unclosed block comment on import line".into(),
        ));
    }
    Ok(out)
}

/// Erases all Lean `-- ...` line comments and nested `/- ... -/` block comments
/// (preserving string/char/guillemet boundaries via `visible_lean_source`) and
/// drops empty/comment-only lines so emitted Mode-M `sources` are 100% comment-free.
fn strip_lean_comments_and_blank_lines(
    raw_body: &str,
    label: &str,
    trim_line_start: bool,
) -> Result<String, DomainError> {
    check_raw_control_chars(raw_body, label)?;
    let without_comments = visible_lean_source(raw_body).map_err(|_| {
        DomainError::BadRequest(format!(
            "{label}: unbalanced Lean comment or string literal"
        ))
    })?;
    let mut out = String::with_capacity(without_comments.len());
    for line in without_comments.lines() {
        let cleaned = if trim_line_start {
            line.trim()
        } else {
            line.trim_end()
        };
        if !cleaned.trim().is_empty() {
            out.push_str(cleaned);
            out.push('\n');
        }
    }
    if out.trim().is_empty() {
        return Err(DomainError::BadRequest(format!(
            "{label}: source must not be empty or comment-only"
        )));
    }
    Ok(out)
}

/// Checks `pmev-server/src/mode_m.rs::proof` lexical restrictions on comment-free
/// Mode-M `proof` module text or theorem signatures.
fn check_mode_m_proof_text(text: &str) -> Result<(), &'static str> {
    for ch in text.chars() {
        match ch {
            '#' => return Err("character `#`"),
            '"' => return Err("string literal `\"`"),
            '«' | '»' => return Err("guillemet identifier `«...»`"),
            '`' => return Err("backtick quotation"),
            _ => {}
        }
    }
    for &pat in &[
        "@[",
        "$(",
        "%[",
        "include_str",
        "simproc",
        "register_",
        "declare_",
    ] {
        if text.contains(pat) {
            return Err(pat);
        }
    }
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if matches!(
            word,
            "module"
                | "def"
                | "opaque"
                | "structure"
                | "inductive"
                | "notation"
                | "abbrev"
                | "prelude"
                | "import"
                | "instance"
                | "set_option"
                | "attribute"
                | "initialize"
                | "builtin_initialize"
                | "unsafe"
                | "partial"
                | "axiom"
                | "syntax"
                | "macro"
                | "elab"
                | "run_cmd"
                | "run_elab"
                | "run_tac"
                | "run_meta"
                | "by_elab"
                | "elab_rules"
                | "macro_rules"
                | "deriving"
                | "sorry"
                | "sorryAx"
                | "admit"
                | "native_decide"
                | "IO"
                | "Lake"
                | "System"
                | "Lean"
                | "Meta"
                | "Elab"
                | "Process"
                | "FS"
                | "extern"
                | "implemented_by"
        ) {
            return Err("restricted Mode-M keyword");
        }
    }
    Ok(())
}

/// Validates a Mode-M `definitions` module body against `pmev-server/src/mode_m.rs::definitions`.
fn check_mode_m_definitions_module<'a>(
    source: &'a str,
    module_name: &'a str,
    known_names: &mut BTreeMap<&'a str, &'a str>,
    visible_modules: &BTreeSet<&str>,
) -> Result<(), DomainError> {
    if !source.is_ascii()
        || source
            .bytes()
            .any(|b| b.is_ascii_control() && !matches!(b, b'\n' | b'\r' | b'\t'))
    {
        return Err(DomainError::BadRequest(format!(
            "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (`definitions` modules must be pure ASCII)"
        )));
    }
    let mut any = false;
    for line in source.lines().filter(|l| !l.trim().is_empty()) {
        let Some(decl) = line.strip_prefix("def ") else {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (`definitions` lines must start with `def <FullName> : Nat|Int|Bool|Prop := <expr>`)"
            )));
        };
        let Some((header, expr)) = decl.split_once(":=") else {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (missing `:=` on single-line `def`)"
            )));
        };
        let Some((name, ty)) = header.split_once(':') else {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (missing `: <Type>` on single-line `def`)"
            )));
        };
        let name = name.trim();
        if !is_valid_module_identifier(name) || check_mode_m_proof_text(name).is_err() {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (invalid definition identifier {name:?}; binders and attributes are not allowed in Mode-M `definitions`)"
            )));
        }
        if !matches!(ty.trim(), "Nat" | "Int" | "Bool" | "Prop") {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (definition {name} type {:?} must be `Nat`, `Int`, `Bool`, or `Prop`)",
                ty.trim()
            )));
        }
        let mut expect_atom = true;
        for token in expr.split_ascii_whitespace() {
            if expect_atom {
                let valid_atom = matches!(token, "true" | "false" | "True" | "False")
                    || token.bytes().all(|b| b.is_ascii_digit())
                    || known_names
                        .get(token)
                        .is_some_and(|owner| visible_modules.contains(owner));
                if !valid_atom {
                    return Err(DomainError::BadRequest(format!(
                        "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (unsupported expression atom {token:?} in definition {name})"
                    )));
                }
            } else if !matches!(token, "+" | "-" | "*" | "=" | "<" | "<=" | "&&" | "||") {
                return Err(DomainError::BadRequest(format!(
                    "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (unsupported operator {token:?} in definition {name})"
                )));
            }
            expect_atom = !expect_atom;
        }
        if expect_atom {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (incomplete right-hand expression in definition {name})"
            )));
        }
        if known_names.insert(name, module_name).is_some() {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (duplicate constant name {name:?})"
            )));
        }
        any = true;
    }
    if !any {
        return Err(DomainError::BadRequest(format!(
            "{PMEV_MANIFEST_REJECTED_CODE}: module {module_name} is outside Mode-M (empty `definitions` module)"
        )));
    }
    Ok(())
}

/// Scans top-of-file blank lines, comments, and `import ...` statements,
/// returning `(extracted_imports, comment_free_body_without_imports)`.
pub fn strip_top_imports(
    raw_code: &str,
    module_name: &str,
) -> Result<(Vec<String>, String), DomainError> {
    let lf = raw_code.replace("\r\n", "\n");
    check_raw_control_chars(&lf, module_name)?;

    let mut extracted = Vec::new();
    let bytes = lf.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let line_end = lf[pos..]
            .find('\n')
            .map(|rel| pos + rel + 1)
            .unwrap_or(bytes.len());
        let line = &lf[pos..line_end];
        let trimmed = line.trim();

        if trimmed.is_empty() || trimmed.starts_with("--") {
            pos = line_end;
            continue;
        }
        if trimmed.starts_with("/-") {
            // Advance across balanced top-of-file block comment.
            let mut depth = 0usize;
            let mut cur = pos;
            let mut closed = false;
            while cur < bytes.len() {
                if cur + 1 < bytes.len() && bytes[cur] == b'/' && bytes[cur + 1] == b'-' {
                    depth += 1;
                    cur += 2;
                } else if cur + 1 < bytes.len() && bytes[cur] == b'-' && bytes[cur + 1] == b'/' {
                    depth -= 1;
                    cur += 2;
                    if depth == 0 {
                        closed = true;
                        break;
                    }
                } else {
                    let ch = lf[cur..].chars().next().unwrap();
                    cur += ch.len_utf8();
                }
            }
            if !closed {
                return Err(DomainError::BadRequest(format!(
                    "module {module_name}: unclosed top-of-file block comment"
                )));
            }
            let after_end = lf[cur..]
                .find('\n')
                .map(|rel| cur + rel + 1)
                .unwrap_or(bytes.len());
            if lf[cur..after_end].trim().is_empty() {
                pos = after_end;
                continue;
            }
            break;
        }

        if matches!(trimmed.split_whitespace().next(), Some("public" | "meta"))
            && trimmed.split_whitespace().nth(1) == Some("import")
        {
            return Err(DomainError::BadRequest(format!(
                "module {module_name}: Mode-M forbids `public import` / `meta import`"
            )));
        }

        let is_import_line = trimmed == "import"
            || trimmed
                .strip_prefix("import")
                .and_then(|rest| rest.chars().next())
                .is_some_and(char::is_whitespace);
        if !is_import_line {
            break;
        }

        let clean_line = strip_inline_comments_on_line(trimmed)?;
        let rest = clean_line.strip_prefix("import").unwrap_or_default().trim();
        if rest.is_empty() {
            return Err(DomainError::BadRequest(format!(
                "module {module_name}: empty `import` statement"
            )));
        }
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.first() == Some(&"all") {
            return Err(DomainError::BadRequest(format!(
                "module {module_name}: Mode-M forbids `import all`"
            )));
        }
        for tok in tokens {
            if !is_valid_module_identifier(tok) {
                return Err(DomainError::BadRequest(format!(
                    "module {module_name}: invalid imported module name {tok:?}"
                )));
            }
            let first = first_segment_lower(tok);
            if first == "lake" || first == "all" {
                return Err(DomainError::BadRequest(format!(
                    "module {module_name}: Mode-M forbids importing {tok:?}"
                )));
            }
            extracted.push(tok.to_owned());
        }
        pos = line_end;
    }

    let remainder = &lf[pos..];
    if remainder.trim().is_empty() {
        return Err(DomainError::BadRequest(format!(
            "module {module_name}: source body is empty after stripping imports"
        )));
    }
    let stripped =
        strip_lean_comments_and_blank_lines(remainder, &format!("module {module_name}"), false)?;
    if contains_whole_word_import(&stripped) {
        return Err(DomainError::BadRequest(format!(
            "module {module_name}: whole-word `import` is forbidden inside Mode-M module body"
        )));
    }
    Ok((extracted, stripped))
}

/// Validates and extracts a fully-qualified ASCII constant name from a Mode-M
/// theorem signature (`theorem <FullName> ...`), matching `pmev_scheduler::dag_l2::plan::constant_name`.
fn signature_constant_name(signature: &str) -> Option<&str> {
    let rest = signature.strip_prefix("theorem ")?.trim_start();
    let end = rest
        .find(|c: char| c.is_whitespace() || "({[⦃:".contains(c))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() || name.len() > 256 || !rest[end..].contains(':') {
        return None;
    }
    let valid = name.split('.').all(|part| {
        let mut bytes = part.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'\'')
    });
    valid.then_some(name)
}

fn validate_and_normalize_signature(
    raw_sig: &str,
    module_name: &str,
) -> Result<(String, String), DomainError> {
    let visible = visible_lean_source(raw_sig).map_err(|_| {
        DomainError::BadRequest(format!(
            "module {module_name}: unbalanced comment or literal in theorem signature"
        ))
    })?;
    let single_line = collapse_ws(&visible);
    if single_line.contains(":=")
        || single_line.contains("--")
        || single_line.contains("/-")
        || single_line
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(DomainError::BadRequest(format!(
            "module {module_name}: theorem signature must not contain `:=`, comments, or control characters"
        )));
    }
    let Some(const_name) = signature_constant_name(&single_line).map(ToOwned::to_owned) else {
        return Err(DomainError::BadRequest(format!(
            "module {module_name}: invalid theorem signature {single_line:?} (expected `theorem <FullAsciiName> ... : <Prop>`)"
        )));
    };
    if KERNEL_AXIOMS.contains(&const_name.as_str()) {
        return Err(DomainError::BadRequest(format!(
            "module {module_name}: theorem name {const_name:?} collides with a kernel axiom"
        )));
    }
    Ok((single_line, const_name))
}

#[derive(Clone, Debug)]
enum ScopeEntry {
    Namespace(Vec<String>),
    Section(Option<String>),
}

/// Scans comment-masked Lean source at top level to:
/// 1. Detect whether any top-level definition keyword (`def`, `abbrev`,
///    `structure`, `inductive`, `class`, `instance`) occurs.
/// 2. Extract all top-level `theorem <Name> ...` headers prior to `:=`,
///    qualifying `<Name>` with any enclosing `namespace ... end` prefix.
fn analyze_top_level_declarations(visible: &str) -> (bool, Vec<String>) {
    let mut has_definition_decl = false;
    let mut extracted_theorems = Vec::new();
    let mut scopes: Vec<ScopeEntry> = Vec::new();

    // Tokenize with byte offsets while tracking `()[]{}``⦃⦄` bracket depth.
    let mut depth = 0usize;
    let bytes = visible.as_bytes();
    let mut i = 0usize;
    let mut line_start = true;
    let mut pending_modifiers = false;

    let is_ident_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '\'' | '.' | '!' | '?');

    while i < bytes.len() {
        let ch = visible[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();

        if ch == '\n' {
            line_start = true;
            if depth == 0 && !pending_modifiers {
                pending_modifiers = false;
            }
            i += ch_len;
            continue;
        }
        if ch.is_whitespace() {
            i += ch_len;
            continue;
        }
        match ch {
            '(' | '[' | '{' | '⦃' => {
                // Skip `@[...]` attribute list at depth 0 while preserving top-level command state.
                depth += 1;
                line_start = false;
                i += ch_len;
                continue;
            }
            ')' | ']' | '}' | '⦄' => {
                depth = depth.saturating_sub(1);
                line_start = false;
                i += ch_len;
                continue;
            }
            '@' if depth == 0
                && (line_start || pending_modifiers)
                && bytes.get(i + 1) == Some(&b'[') =>
            {
                pending_modifiers = true;
                i += 1;
                continue;
            }
            _ => {}
        }

        if depth == 0 && (ch.is_alphabetic() || ch == '_') {
            let start = i;
            while i < bytes.len() {
                let c = visible[i..].chars().next().unwrap();
                if is_ident_char(c) {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            let word = &visible[start..i];
            let at_cmd_head = line_start || pending_modifiers;
            line_start = false;

            if at_cmd_head {
                if matches!(
                    word,
                    "noncomputable"
                        | "private"
                        | "protected"
                        | "scoped"
                        | "local"
                        | "partial"
                        | "unsafe"
                ) {
                    pending_modifiers = true;
                    continue;
                }
                pending_modifiers = false;

                if matches!(
                    word,
                    "def" | "abbrev" | "structure" | "inductive" | "class" | "instance"
                ) {
                    has_definition_decl = true;
                    continue;
                }

                if word == "namespace" {
                    let rest_line = visible[i..].lines().next().unwrap_or("").trim();
                    if let Some(ns) = rest_line.split_whitespace().next() {
                        if is_valid_module_identifier(ns) {
                            let segs: Vec<String> = ns.split('.').map(ToOwned::to_owned).collect();
                            scopes.push(ScopeEntry::Namespace(segs));
                        }
                    }
                    continue;
                }
                if word == "section" {
                    let rest_line = visible[i..].lines().next().unwrap_or("").trim();
                    let name = rest_line
                        .split_whitespace()
                        .next()
                        .filter(|s| is_valid_module_identifier(s))
                        .map(ToOwned::to_owned);
                    scopes.push(ScopeEntry::Section(name));
                    continue;
                }
                if word == "end" {
                    let rest_line = visible[i..].lines().next().unwrap_or("").trim();
                    if let Some(target) = rest_line.split_whitespace().next() {
                        if let Some(ScopeEntry::Namespace(segs)) = scopes.last() {
                            let joined = segs.join(".");
                            if joined == target || segs.last().map(String::as_str) == Some(target) {
                                scopes.pop();
                            }
                        } else if let Some(ScopeEntry::Section(Some(sec))) = scopes.last() {
                            if sec == target {
                                scopes.pop();
                            }
                        }
                    } else {
                        scopes.pop();
                    }
                    continue;
                }

                if word == "theorem" {
                    // Scan forward from `i` until top-level `:=` at bracket depth 0.
                    let mut scan = i;
                    let mut inner_depth = 0usize;
                    let mut assign_pos = None;
                    while scan < bytes.len() {
                        let c = visible[scan..].chars().next().unwrap();
                        match c {
                            '(' | '[' | '{' | '⦃' => inner_depth += 1,
                            ')' | ']' | '}' | '⦄' => {
                                inner_depth = inner_depth.saturating_sub(1);
                            }
                            ':' if inner_depth == 0 && visible[scan..].starts_with(":=") => {
                                assign_pos = Some(scan);
                                break;
                            }
                            _ => {}
                        }
                        scan += c.len_utf8();
                    }
                    if let Some(end_hdr) = assign_pos {
                        let raw_after_thm = visible[i..end_hdr].trim();
                        let name_end = raw_after_thm
                            .find(|c: char| c.is_whitespace() || "({[⦃:".contains(c))
                            .unwrap_or(raw_after_thm.len());
                        let decl_name = &raw_after_thm[..name_end];
                        let tail = &raw_after_thm[name_end..];
                        let ns_prefix: Vec<&str> = scopes
                            .iter()
                            .filter_map(|s| match s {
                                ScopeEntry::Namespace(segs) => {
                                    Some(segs.iter().map(String::as_str))
                                }
                                ScopeEntry::Section(_) => None,
                            })
                            .flatten()
                            .collect();
                        let full_name = if ns_prefix.is_empty() {
                            decl_name.to_owned()
                        } else {
                            let prefix_joined = ns_prefix.join(".");
                            if decl_name.starts_with(&format!("{prefix_joined}.")) {
                                decl_name.to_owned()
                            } else {
                                format!("{prefix_joined}.{decl_name}")
                            }
                        };
                        let header = collapse_ws(&format!("theorem {full_name}{tail}"));
                        extracted_theorems.push(header);
                        i = end_hdr + 2;
                        continue;
                    }
                }
            }
            continue;
        }

        line_start = false;
        pending_modifiers = false;
        i += ch_len;
    }

    (has_definition_decl, extracted_theorems)
}

fn is_pmev_dag_import_allowed(module: &str, allowed: &BTreeSet<String>) -> bool {
    let first = first_segment_lower(module);
    if first == "lake" || first == "all" {
        return false;
    }
    if (module == "Init"
        || module.starts_with("Init.")
        || module == "Std"
        || module.starts_with("Std."))
        && (allowed.contains("Mathlib") || allowed.contains("Init") || allowed.contains("Std"))
    {
        return true;
    }
    import_permitted(module, allowed)
}

fn topological_order(deps: &[Vec<usize>]) -> Option<Vec<usize>> {
    let mut waiting: Vec<usize> = deps.iter().map(Vec::len).collect();
    let mut dependents = vec![Vec::new(); deps.len()];
    for (idx, list) in deps.iter().enumerate() {
        for &d in list {
            dependents[d].push(idx);
        }
    }
    let mut ready: BinaryHeap<Reverse<usize>> = (0..deps.len())
        .filter(|&i| waiting[i] == 0)
        .map(Reverse)
        .collect();
    let mut order = Vec::with_capacity(deps.len());
    while let Some(Reverse(idx)) = ready.pop() {
        order.push(idx);
        for &dep_user in &dependents[idx] {
            waiting[dep_user] -= 1;
            if waiting[dep_user] == 0 {
                ready.push(Reverse(dep_user));
            }
        }
    }
    (order.len() == deps.len()).then_some(order)
}

fn reachable_closure(deps: &[Vec<usize>], roots: &[usize]) -> HashSet<usize> {
    let mut visited = HashSet::new();
    let mut stack: Vec<usize> = roots.to_vec();
    while let Some(node) = stack.pop() {
        if visited.insert(node) {
            stack.extend(&deps[node]);
        }
    }
    visited
}

fn extract_signature_return_type(sig: &str) -> &str {
    let Some(rest) = sig.strip_prefix("theorem ") else {
        return "";
    };
    let name_end = rest
        .find(|c: char| c.is_whitespace() || "({[⦃:".contains(c))
        .unwrap_or(rest.len());
    let after_name = &rest[name_end..];
    let mut depth = 0usize;
    for (idx, ch) in after_name.char_indices() {
        match ch {
            '(' | '[' | '{' | '⦃' => depth += 1,
            ')' | ']' | '}' | '⦄' => depth = depth.saturating_sub(1),
            ':' if depth == 0 && !after_name[idx..].starts_with(":=") => {
                return after_name[idx + 1..].trim().trim_matches(['(', ')']).trim();
            }
            _ => {}
        }
    }
    ""
}

fn select_user_root_theorem<'a>(
    signatures: &'a [String],
    orig_theorem_name: Option<&str>,
) -> (&'a str, &'a str) {
    let parsed: Vec<(&str, &str)> = signatures
        .iter()
        .filter_map(|s| signature_constant_name(s).map(|c| (s.as_str(), c)))
        .collect();
    if let Some(orig) = orig_theorem_name {
        let suffix = format!(".{orig}");
        if let Some(&hit) = parsed
            .iter()
            .find(|(_, c)| *c == orig || c.ends_with(&suffix))
        {
            return hit;
        }
    }
    for preferred_suffix in [".goal", ".main", ".root"] {
        if let Some(&hit) = parsed.iter().find(|(_, c)| c.ends_with(preferred_suffix)) {
            return hit;
        }
    }
    parsed
        .last()
        .copied()
        .expect("proof module validated to have >= 1 signature")
}

/// Validates, strips imports, infers roles/signatures, enforces grayscale byte
/// budgets, appends the Host `PmSeal.Anchor` Soundness Anchor root module, and
/// emits a deterministic `PmevDagManifest` + `sources` map.
pub fn package_pmev_dag_modules(
    ctx: &LeafVerificationContext,
    raw_modules: &[PmevRawModuleInput],
    supplemental_proof_body: &str,
    supplemental_helpers: &str,
    submitted_imports: Option<&[String]>,
) -> Result<PackagedPmevDag, DomainError> {
    if raw_modules.is_empty() || raw_modules.len() > MAX_PMEV_DAG_MODULES {
        return Err(DomainError::BadRequest(format!(
            "modules must contain between 1 and {MAX_PMEV_DAG_MODULES} entries (got {})",
            raw_modules.len()
        )));
    }
    if !ctx.shared_prelude.trim().is_empty() {
        return Err(DomainError::BadRequest(
            "multi-file Mode-M `modules` verification does not support tasks with non-empty `shared_prelude`; use single-file verification (`verifier_channel = \"pmev\"` without `modules`) or move shared definitions into explicit Mode-M `definitions` modules".into(),
        ));
    }
    if !supplemental_helpers.trim().is_empty() {
        return Err(DomainError::BadRequest(
            "helpers cannot be combined with multi-file `modules`; place helper definitions or lemmas in dedicated modules".into(),
        ));
    }

    let (task_effective_imports, allowed_imports) = leaf_imports(ctx, submitted_imports)?;

    // Pass 1: validate per-module and total raw byte budgets + resolve unique module names.
    let mut raw_total_bytes = 0usize;
    let mut split_hints = Vec::new();
    let mut resolved_names = Vec::with_capacity(raw_modules.len());
    let mut name_to_idx: HashMap<String, usize> = HashMap::with_capacity(raw_modules.len());
    let mut folded_names: HashSet<String> = HashSet::with_capacity(raw_modules.len());

    for (idx, raw) in raw_modules.iter().enumerate() {
        let name = resolve_module_name(raw)?;
        if !folded_names.insert(name.to_ascii_lowercase()) {
            return Err(DomainError::BadRequest(format!(
                "duplicate module name {name:?} (module names must be case-insensitively unique)"
            )));
        }
        if raw.code.trim().is_empty() {
            return Err(DomainError::BadRequest(format!(
                "module {name}: `code` must not be empty"
            )));
        }
        if raw.code.len() > MAX_PMEV_MODULE_SOURCE_BYTES {
            return Err(DomainError::BadRequest(format!(
                "module {name} ({} bytes) exceeds 4 MiB per-module limit ({MAX_PMEV_MODULE_SOURCE_BYTES} bytes)",
                raw.code.len()
            )));
        }
        raw_total_bytes = raw_total_bytes.saturating_add(raw.code.len());
        if raw_total_bytes > MAX_PMEV_TOTAL_SOURCE_BYTES {
            return Err(DomainError::BadRequest(format!(
                "multi-file modules total source ({raw_total_bytes} bytes) exceeds 16 MiB limit ({MAX_PMEV_TOTAL_SOURCE_BYTES} bytes)"
            )));
        }
        if raw.code.len() > SOFT_PMEV_MODULE_SPLIT_BYTES {
            split_hints.push(format!(
                "module {name} is {} bytes (> 512 KiB); consider splitting into smaller parallel sub-modules",
                raw.code.len()
            ));
        }
        name_to_idx.insert(name.clone(), idx);
        resolved_names.push(name);
    }
    if !supplemental_proof_body.trim().is_empty() {
        if supplemental_proof_body.len() > MAX_PMEV_MODULE_SOURCE_BYTES {
            return Err(DomainError::BadRequest(format!(
                "proof_body ({} bytes) exceeds 4 MiB per-module limit ({MAX_PMEV_MODULE_SOURCE_BYTES} bytes)",
                supplemental_proof_body.len()
            )));
        }
        raw_total_bytes = raw_total_bytes.saturating_add(supplemental_proof_body.len());
        if raw_total_bytes > MAX_PMEV_TOTAL_SOURCE_BYTES {
            return Err(DomainError::BadRequest(format!(
                "multi-file modules + proof_body total source ({raw_total_bytes} bytes) exceeds 16 MiB limit ({MAX_PMEV_TOTAL_SOURCE_BYTES} bytes)"
            )));
        }
    }

    // Pass 2: strip top-of-file imports, classify internal `deps` vs external `imports`,
    // infer `role` & `signatures`, and enforce the strict 2 MiB `definitions` budget.
    struct StagedModule {
        module_name: String,
        role: PmevDagRole,
        stripped_code: String,
        source_sha256: String,
        deps: Vec<String>,
        imports: BTreeSet<String>,
        signatures: Vec<String>,
        is_root_flag: bool,
    }

    let mut definitions_raw_bytes = 0usize;
    let mut definitions_stripped_bytes = 0usize;
    let mut seen_constants: HashSet<String> =
        KERNEL_AXIOMS.iter().map(|s| (*s).to_owned()).collect();
    let mut all_external_imports: BTreeSet<String> = task_effective_imports.clone();
    let mut staged: Vec<StagedModule> = Vec::with_capacity(raw_modules.len());

    for (idx, raw) in raw_modules.iter().enumerate() {
        let name = &resolved_names[idx];
        let (extracted_imports, mut stripped_code) = strip_top_imports(&raw.code, name)?;
        let visible = mask_lean_comments_and_strings(&stripped_code).map_err(|_| {
            DomainError::BadRequest(format!(
                "module {name}: unbalanced Lean comment or string literal"
            ))
        })?;
        if visible.trim().is_empty() {
            return Err(DomainError::BadRequest(format!(
                "module {name}: source must not be comment-only"
            )));
        }
        if contains_placeholder_token(&visible)? {
            return Err(DomainError::BadRequest(format!(
                "module {name}: Mode-M multi-file verification forbids `sorry` / `admit` placeholders"
            )));
        }

        let (has_def_decl, auto_theorems) = analyze_top_level_declarations(&visible);
        let has_explicit_sigs = raw.signatures.as_ref().is_some_and(|list| !list.is_empty());
        let role = match raw.role.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some("definitions") => PmevDagRole::Definitions,
            Some("proof") => PmevDagRole::Proof,
            Some(other) => {
                return Err(DomainError::BadRequest(format!(
                    "module {name}: invalid role {other:?} (expected \"definitions\" or \"proof\")"
                )));
            }
            None => {
                if has_def_decl && !has_explicit_sigs {
                    PmevDagRole::Definitions
                } else {
                    PmevDagRole::Proof
                }
            }
        };

        if role == PmevDagRole::Definitions {
            if has_explicit_sigs {
                return Err(DomainError::BadRequest(format!(
                    "module {name}: `definitions` module must not declare `signatures`"
                )));
            }
            // Mode-M `definitions` lines must begin at column 0 (`def ...`).
            stripped_code = strip_lean_comments_and_blank_lines(
                &stripped_code,
                &format!("module {name}"),
                true,
            )?;
            definitions_raw_bytes = definitions_raw_bytes.saturating_add(raw.code.len());
            definitions_stripped_bytes =
                definitions_stripped_bytes.saturating_add(stripped_code.len());
            let effective_def_bytes = definitions_raw_bytes.max(definitions_stripped_bytes);
            if effective_def_bytes > MAX_PMEV_DEFINITIONS_BUDGET_BYTES {
                return Err(DomainError::BadRequest(format!(
                    "{DEFINITIONS_BUDGET_EXCEEDED_CODE}: total definitions source ({effective_def_bytes} bytes) exceeds 2 MiB limit ({MAX_PMEV_DEFINITIONS_BUDGET_BYTES} bytes)"
                )));
            }
        } else if let Err(bad_item) = check_mode_m_proof_text(&stripped_code) {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: module {name} is outside Mode-M (forbidden {bad_item} in proof module)"
            )));
        }

        // Partition explicit deps, explicit imports, and stripped top-of-file imports.
        let mut dep_set: BTreeSet<String> = BTreeSet::new();
        if let Some(explicit_deps) = &raw.deps {
            for dep in explicit_deps {
                let trimmed = dep.trim();
                if !name_to_idx.contains_key(trimmed) {
                    return Err(DomainError::BadRequest(format!(
                        "module {name} depends on unknown module {trimmed:?}"
                    )));
                }
                if trimmed == name {
                    return Err(DomainError::BadRequest(format!(
                        "module {name} cannot depend on itself"
                    )));
                }
                dep_set.insert(trimmed.to_owned());
            }
        }

        let mut ext_imports: BTreeSet<String> = BTreeSet::new();
        for item in raw
            .imports
            .iter()
            .flatten()
            .map(String::as_str)
            .chain(extracted_imports.iter().map(String::as_str))
        {
            let trimmed = item.trim();
            if !is_valid_module_identifier(trimmed) {
                return Err(DomainError::BadRequest(format!(
                    "module {name}: invalid import module name {trimmed:?}"
                )));
            }
            if name_to_idx.contains_key(trimmed) {
                if trimmed == name {
                    return Err(DomainError::BadRequest(format!(
                        "module {name} cannot import itself"
                    )));
                }
                dep_set.insert(trimmed.to_owned());
            } else {
                if !is_pmev_dag_import_allowed(trimmed, &allowed_imports) {
                    return Err(DomainError::BadRequest(format!(
                        "module {name}: import {trimmed} is not allowed"
                    )));
                }
                ext_imports.insert(trimmed.to_owned());
                all_external_imports.insert(trimmed.to_owned());
            }
        }

        if dep_set.is_empty() && ext_imports.is_empty() {
            if !is_pmev_dag_import_allowed("Init", &allowed_imports) {
                if let Some(default_imp) = task_effective_imports.iter().next() {
                    ext_imports.insert(default_imp.clone());
                } else {
                    ext_imports.insert("Init".to_owned());
                }
            } else {
                ext_imports.insert("Init".to_owned());
            }
            all_external_imports.extend(ext_imports.iter().cloned());
        }

        let mut signatures = Vec::new();
        if role == PmevDagRole::Proof {
            let candidates: Vec<String> = if has_explicit_sigs {
                raw.signatures.clone().unwrap_or_default()
            } else {
                auto_theorems
            };
            if candidates.is_empty() {
                return Err(DomainError::BadRequest(format!(
                    "proof module {name} must declare at least one top-level `theorem ... :=` or explicit `signatures`"
                )));
            }
            for cand in &candidates {
                let (norm_sig, const_name) = validate_and_normalize_signature(cand, name)?;
                if let Err(bad_item) = check_mode_m_proof_text(&norm_sig) {
                    return Err(DomainError::BadRequest(format!(
                        "{PMEV_MANIFEST_REJECTED_CODE}: module {name} signature is outside Mode-M (forbidden {bad_item})"
                    )));
                }
                if !seen_constants.insert(const_name.clone()) {
                    return Err(DomainError::BadRequest(format!(
                        "duplicate theorem constant {const_name:?} in module {name}"
                    )));
                }
                signatures.push(norm_sig);
            }
        }

        let source_sha256 = sha256_hex(stripped_code.as_bytes());
        staged.push(StagedModule {
            module_name: name.clone(),
            role,
            stripped_code,
            source_sha256,
            deps: dep_set.into_iter().collect(),
            imports: ext_imports,
            signatures,
            is_root_flag: raw.is_root.unwrap_or(false),
        });
    }

    // Check external import root collision with user module first segments (`Plan::parse` rule).
    let external_roots: HashSet<String> = all_external_imports
        .iter()
        .map(|m| first_segment_lower(m))
        .collect();
    for m in &staged {
        let first = first_segment_lower(&m.module_name);
        if external_roots.contains(&first) {
            return Err(DomainError::BadRequest(format!(
                "module {:?} shares top-level root {:?} with an external import",
                m.module_name, first
            )));
        }
    }

    // Pass 3: DAG dependency graph validation (`definitions` cannot depend on `proof`, acyclic, root).
    let mut dep_indices: Vec<Vec<usize>> = Vec::with_capacity(staged.len());
    let mut has_dependent = vec![false; staged.len()];
    for m in &staged {
        let mut indices = Vec::with_capacity(m.deps.len());
        for dep_name in &m.deps {
            let dep_idx = name_to_idx[dep_name];
            if m.role == PmevDagRole::Definitions && staged[dep_idx].role == PmevDagRole::Proof {
                return Err(DomainError::BadRequest(format!(
                    "definitions module {} cannot depend on proof module {}",
                    m.module_name, dep_name
                )));
            }
            has_dependent[dep_idx] = true;
            indices.push(dep_idx);
        }
        dep_indices.push(indices);
    }

    let order = topological_order(&dep_indices).ok_or_else(|| {
        DomainError::BadRequest("multi-file `modules` dependencies contain a cycle".into())
    })?;

    let explicit_roots: Vec<usize> = staged
        .iter()
        .enumerate()
        .filter_map(|(i, m)| m.is_root_flag.then_some(i))
        .collect();
    if explicit_roots.len() > 1 {
        return Err(DomainError::BadRequest(
            "at most one module in `modules` may set `is_root: true`".into(),
        ));
    }
    let sink_indices: Vec<usize> = (0..staged.len()).filter(|&i| !has_dependent[i]).collect();
    let user_root_idx = if let Some(&root_idx) = explicit_roots.first() {
        root_idx
    } else if sink_indices.len() == 1 {
        sink_indices[0]
    } else {
        return Err(DomainError::BadRequest(
            "ambiguous root module in `modules`: mark one proof module with `is_root: true` or ensure a single sink module".into(),
        ));
    };
    if staged[user_root_idx].role != PmevDagRole::Proof {
        return Err(DomainError::BadRequest(format!(
            "root module {} must have role \"proof\"",
            staged[user_root_idx].module_name
        )));
    }

    let has_supplemental_body = !supplemental_proof_body.trim().is_empty();
    let anchor_dep_indices: Vec<usize> = if has_supplemental_body {
        sink_indices.clone()
    } else {
        vec![user_root_idx]
    };
    let reachable = reachable_closure(&dep_indices, &anchor_dep_indices);
    if let Some(unused_idx) = (0..staged.len()).find(|i| !reachable.contains(i)) {
        return Err(DomainError::BadRequest(format!(
            "module {} is not reachable from root module {}",
            staged[unused_idx].module_name, staged[user_root_idx].module_name
        )));
    }

    // Pass 4: Build Host-authored Soundness Anchor (`PmSeal.Anchor`) binding `ctx.statement`.
    let normalized_stmt = normalize_statement(&ctx.statement, "node statement")?;
    let parsed_stmt = if normalized_stmt.starts_with("theorem ") {
        Some(parse_theorem_statement(&normalized_stmt).ok_or_else(|| {
            DomainError::BadRequest("invalid theorem statement syntax on claimed node".into())
        })?)
    } else {
        None
    };

    let mut seen_dep_ids = BTreeSet::new();
    let mut used_binders = BTreeSet::new();
    let mut node_dep_binders: Vec<(String, String)> = Vec::with_capacity(ctx.deps.len());
    for dep in &ctx.deps {
        if !seen_dep_ids.insert(dep.node_id.as_str()) {
            return Err(DomainError::BadRequest(
                "duplicate dependency hypothesis name".into(),
            ));
        }
        let dep_type = glue_child_proposition_type(&dep.statement)?;
        let binder = sanitize_lean_binder(&dep.node_id, &mut used_binders);
        node_dep_binders.push((binder, dep_type));
    }

    let inner_target_type = match &parsed_stmt {
        Some(parsed) => parsed.type_expr(),
        None => proposition_term(&normalized_stmt),
    };
    let full_pi_type = if node_dep_binders.is_empty() {
        collapse_ws(&inner_target_type)
    } else {
        let binders = node_dep_binders
            .iter()
            .map(|(b, ty)| format!("({b} : {ty})"))
            .collect::<Vec<_>>()
            .join(" ");
        collapse_ws(&format!("(∀ {binders}, {inner_target_type})"))
    };

    let (anchor_sig, anchor_code) = if !has_supplemental_body {
        let orig_name = parsed_stmt.as_ref().map(|p| p.name);
        let (selected_sig, selected_const) =
            select_user_root_theorem(&staged[user_root_idx].signatures, orig_name);
        let claimed_core = parsed_stmt
            .as_ref()
            .map(|p| p.return_type)
            .unwrap_or(normalized_stmt.as_str())
            .trim()
            .trim_matches(['(', ')'])
            .trim();
        let user_ret = extract_signature_return_type(selected_sig);
        if claimed_core != "True" && user_ret == "True" {
            return Err(DomainError::BadRequest(format!(
                "soundness_anchor_mismatch: root module {} theorem {selected_const} proves `True`, which does not match claimed node {}'s frozen statement",
                staged[user_root_idx].module_name, ctx.node_id
            )));
        }
        let sig = collapse_ws(&format!(
            "theorem {SOUNDNESS_ANCHOR_THEOREM} : {full_pi_type}"
        ));
        validate_and_normalize_signature(&sig, SOUNDNESS_ANCHOR_MODULE)?;
        if let Err(bad_item) = check_mode_m_proof_text(&sig) {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: claimed node statement is outside Mode-M (forbidden {bad_item})"
            )));
        }
        // Use tactic `exact <selected_const>` (without `@`) so leading implicit `{...}`,
        // strict-implicit `⦃...⦄`, and typeclass `[...]` binders auto-introduced by Lean 4
        // unify cleanly against `<selected_const>`; when `ctx.deps` are present, fall back
        // to `intros; apply <selected_const> <;> assumption` if user placed implicit binders
        // before dependency hypotheses.
        let code = if node_dep_binders.is_empty() {
            format!("{sig} := by\n  exact {selected_const}\n")
        } else {
            format!(
                "{sig} := by\n  first\n  | exact {selected_const}\n  | (intros; apply {selected_const} <;> assumption)\n"
            )
        };
        (sig, code)
    } else {
        if contains_whole_word_import(supplemental_proof_body) {
            return Err(DomainError::BadRequest(
                "proof_body in multi-file `modules` mode must not contain `import`".into(),
            ));
        }
        check_multi_file_fragment(supplemental_proof_body, "proof_body", false)?;
        let vis_body = mask_lean_comments_and_strings(supplemental_proof_body)
            .map_err(|_| DomainError::BadRequest("unbalanced comment in proof_body".into()))?;
        if contains_placeholder_token(&vis_body)? {
            return Err(DomainError::BadRequest(
                "Mode-M multi-file verification forbids `sorry` / `admit` in proof_body".into(),
            ));
        }
        let clean_body =
            strip_lean_comments_and_blank_lines(supplemental_proof_body, "proof_body", false)?;
        if let Err(bad_item) = check_mode_m_proof_text(&clean_body) {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: proof_body is outside Mode-M (forbidden {bad_item})"
            )));
        }
        let header = if node_dep_binders.is_empty() {
            if let Some(parsed) = &parsed_stmt {
                if !parsed.binders.is_empty() {
                    collapse_ws(&format!(
                        "theorem {SOUNDNESS_ANCHOR_THEOREM} {} : {}",
                        parsed.binders, parsed.return_type
                    ))
                } else {
                    collapse_ws(&format!(
                        "theorem {SOUNDNESS_ANCHOR_THEOREM} : {full_pi_type}"
                    ))
                }
            } else {
                collapse_ws(&format!(
                    "theorem {SOUNDNESS_ANCHOR_THEOREM} : {full_pi_type}"
                ))
            }
        } else {
            let binders = node_dep_binders
                .iter()
                .map(|(b, ty)| format!("({b} : {ty})"))
                .collect::<Vec<_>>()
                .join(" ");
            collapse_ws(&format!(
                "theorem {SOUNDNESS_ANCHOR_THEOREM} {binders} : {}",
                collapse_ws(&inner_target_type)
            ))
        };
        validate_and_normalize_signature(&header, SOUNDNESS_ANCHOR_MODULE)?;
        if let Err(bad_item) = check_mode_m_proof_text(&header) {
            return Err(DomainError::BadRequest(format!(
                "{PMEV_MANIFEST_REJECTED_CODE}: claimed node statement is outside Mode-M (forbidden {bad_item})"
            )));
        }
        let code = format!(
            "{header} :=\n{}\n",
            indent_lines(clean_body.trim_end_matches('\n'), "  ")
        );
        (header, code)
    };

    let anchor_imports: BTreeSet<String> = if task_effective_imports.is_empty() {
        BTreeSet::from(["Init".to_owned()])
    } else {
        task_effective_imports.clone()
    };
    let anchor_deps: Vec<String> = anchor_dep_indices
        .iter()
        .map(|&i| staged[i].module_name.clone())
        .collect();
    let anchor_sha256 = sha256_hex(anchor_code.as_bytes());

    // Pass 4b: Full Mode-M `definitions` scope & grammar precheck matching `pmev-server/src/mode_m.rs`.
    let mut mode_m_names: BTreeMap<&str, &str> = BTreeMap::new();
    for m in &staged {
        for sig in &m.signatures {
            if let Some(const_name) = signature_constant_name(sig) {
                mode_m_names.insert(const_name, m.module_name.as_str());
            }
        }
    }
    if let Some(anchor_const) = signature_constant_name(&anchor_sig) {
        mode_m_names.insert(anchor_const, SOUNDNESS_ANCHOR_MODULE);
    }
    for &idx in &order {
        let m = &staged[idx];
        if m.role == PmevDagRole::Definitions {
            let mut visible_mods: BTreeSet<&str> = BTreeSet::new();
            let mut stack = vec![idx];
            while let Some(cur) = stack.pop() {
                if visible_mods.insert(staged[cur].module_name.as_str()) {
                    stack.extend(dep_indices[cur].iter().copied());
                }
            }
            check_mode_m_definitions_module(
                &m.stripped_code,
                &m.module_name,
                &mut mode_m_names,
                &visible_mods,
            )?;
        }
    }

    // Pass 5: Emit deterministic topologically-ordered `PmevDagManifest` and `sources` map.
    let mut manifest_modules = Vec::with_capacity(staged.len() + 1);
    let mut sources: BTreeMap<String, String> = BTreeMap::new();
    let mut modules_summary = Vec::with_capacity(staged.len());
    let mut assembled_bytes = 0usize;

    for &idx in &order {
        let m = &staged[idx];
        assembled_bytes = assembled_bytes.saturating_add(m.stripped_code.len());
        sources.insert(m.source_sha256.clone(), m.stripped_code.clone());
        modules_summary.push(json!({
            "module_name": m.module_name,
            "role": m.role.as_str(),
            "source_sha256": m.source_sha256,
            "bytes": m.stripped_code.len(),
            "deps": m.deps,
            "imports": m.imports,
            "signature_count": m.signatures.len(),
        }));
        manifest_modules.push(PmevDagManifestModule {
            module_name: m.module_name.clone(),
            role: m.role,
            source_sha256: m.source_sha256.clone(),
            deps: m.deps.clone(),
            imports: m.imports.clone(),
            signatures: m.signatures.clone(),
        });
    }

    if anchor_code.len() > MAX_PMEV_HOST_ANCHOR_HEADROOM_BYTES {
        return Err(DomainError::BadRequest(format!(
            "soundness anchor module ({} bytes) exceeds {MAX_PMEV_HOST_ANCHOR_HEADROOM_BYTES} byte headroom",
            anchor_code.len()
        )));
    }
    assembled_bytes = assembled_bytes.saturating_add(anchor_code.len());
    sources.insert(anchor_sha256.clone(), anchor_code);
    manifest_modules.push(PmevDagManifestModule {
        module_name: SOUNDNESS_ANCHOR_MODULE.to_owned(),
        role: PmevDagRole::Proof,
        source_sha256: anchor_sha256,
        deps: anchor_deps,
        imports: anchor_imports,
        signatures: vec![anchor_sig],
    });
    let unique_sources_bytes: usize = sources
        .values()
        .fold(0usize, |acc, s| acc.saturating_add(s.len()));
    if manifest_modules.len() > MAX_PMEV_WIRE_DAG_MODULES
        || sources.len() > MAX_PMEV_WIRE_DAG_MODULES
    {
        return Err(DomainError::BadRequest(format!(
            "assembled DAG manifest module count ({}) exceeds wire limit ({MAX_PMEV_WIRE_DAG_MODULES})",
            manifest_modules.len()
        )));
    }
    if assembled_bytes > MAX_PMEV_WIRE_TOTAL_SOURCE_BYTES
        || unique_sources_bytes > MAX_PMEV_WIRE_TOTAL_SOURCE_BYTES
    {
        return Err(DomainError::BadRequest(format!(
            "assembled DAG wire source ({assembled_bytes} bytes) exceeds wire limit ({MAX_PMEV_WIRE_TOTAL_SOURCE_BYTES} bytes)"
        )));
    }

    let manifest = PmevDagManifest {
        schema_version: DAG_SCHEMA_VERSION,
        root: SOUNDNESS_ANCHOR_MODULE.to_owned(),
        modules: manifest_modules,
    };
    let manifest_json = serde_json::to_string(&manifest)
        .map_err(|e| DomainError::Internal(format!("serialize DAG_L2 manifest: {e}")))?;
    let manifest_sha256 = sha256_hex(manifest_json.as_bytes());
    let user_root_module = staged[user_root_idx].module_name.clone();
    let user_module_count = staged.len();
    let manifest_module_count = manifest.modules.len();
    let definitions_bytes = definitions_raw_bytes.max(definitions_stripped_bytes);

    let settled_proof_body = if has_supplemental_body && supplemental_proof_body.len() <= 65_536 {
        supplemental_proof_body.to_owned()
    } else {
        format!(
            "-- verified via PMEV lean4:dag-l2 (manifest_sha256: {manifest_sha256}, user_root: {user_root_module}, modules: {user_module_count})\n"
        )
    };

    Ok(PackagedPmevDag {
        manifest,
        manifest_json,
        manifest_sha256,
        sources,
        effective_imports: all_external_imports,
        root_module: SOUNDNESS_ANCHOR_MODULE.to_owned(),
        user_root_module,
        user_module_count,
        manifest_module_count,
        raw_total_bytes,
        definitions_bytes,
        assembled_bytes,
        split_hints,
        modules_summary,
        settled_proof_body,
        settled_helpers: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ctx(statement: &str) -> LeafVerificationContext {
        LeafVerificationContext {
            node_id: "n_gray_1".into(),
            task_id: "t_gray_1".into(),
            node_version: 1,
            lease_epoch: 1,
            status: "LEASED".into(),
            statement: statement.into(),
            task_imports: vec!["Init".into()],
            allowed_imports: vec!["Mathlib".into(), "Init".into()],
            backend: "lean".into(),
            ..Default::default()
        }
    }

    #[test]
    fn auto_packager_normalizes_paths_strips_imports_infers_roles_and_seals_root() {
        let ctx = sample_ctx("42 + 0 = 42");
        let modules = vec![
            PmevRawModuleInput {
                path: Some("GrayWork/Defs.lean".into()),
                code: "import Init\n-- top comment\ndef GrayWork.myConst : Nat := 42\n".into(),
                ..Default::default()
            },
            PmevRawModuleInput {
                path: Some("./GrayWork/LemmaA.lean".into()),
                code: "import GrayWork.Defs\ntheorem GrayWork.LemmaA.ok : GrayWork.myConst = 42 := rfl\n".into(),
                ..Default::default()
            },
            PmevRawModuleInput {
                module_name: Some("GrayWork.Root".into()),
                code: "import GrayWork.Defs\nimport GrayWork.LemmaA\nnamespace GrayWork.Root\ntheorem main : 42 + 0 = 42 := by\n  have h := GrayWork.LemmaA.ok\n  rfl\nend GrayWork.Root\n".into(),
                ..Default::default()
            },
        ];

        let packaged = package_pmev_dag_modules(&ctx, &modules, "", "", None).unwrap();
        assert_eq!(packaged.user_module_count, 3);
        assert_eq!(packaged.manifest_module_count, 4);
        assert_eq!(packaged.root_module, "PmSeal.Anchor");
        assert_eq!(packaged.user_root_module, "GrayWork.Root");
        assert_eq!(packaged.manifest.modules[0].module_name, "GrayWork.Defs");
        assert_eq!(packaged.manifest.modules[0].role, PmevDagRole::Definitions);
        assert_eq!(
            packaged.manifest.modules[0].imports,
            BTreeSet::from(["Init".to_owned()])
        );
        assert_eq!(packaged.manifest.modules[1].module_name, "GrayWork.LemmaA");
        assert_eq!(packaged.manifest.modules[1].role, PmevDagRole::Proof);
        assert_eq!(packaged.manifest.modules[1].deps, vec!["GrayWork.Defs"]);
        assert_eq!(
            packaged.manifest.modules[1].signatures,
            vec!["theorem GrayWork.LemmaA.ok : GrayWork.myConst = 42"]
        );
        assert_eq!(
            packaged.manifest.modules[2].signatures,
            vec!["theorem GrayWork.Root.main : 42 + 0 = 42"]
        );
        // Every stripped source must be 100% free of whole-word `import`.
        for src in packaged.sources.values() {
            assert!(
                !contains_whole_word_import(src),
                "unexpected import in {src:?}"
            );
        }
        // Anchor module binds directly to `42 + 0 = 42` via `by exact GrayWork.Root.main`.
        let anchor = packaged.manifest.modules.last().unwrap();
        assert_eq!(anchor.module_name, "PmSeal.Anchor");
        assert_eq!(anchor.deps, vec!["GrayWork.Root"]);
        let anchor_src = &packaged.sources[&anchor.source_sha256];
        assert!(anchor_src.contains("theorem PmSeal.Anchor.goal : (42 + 0 = 42) := by"));
        assert!(anchor_src.contains("exact GrayWork.Root.main"));
        // Stripped `definitions` source is 100% comment-free and starts with `def `.
        let def_src = &packaged.sources[&packaged.manifest.modules[0].source_sha256];
        assert_eq!(def_src, "def GrayWork.myConst : Nat := 42\n");
    }

    #[test]
    fn f01_f04_f06_64_modules_comments_implicit_binders_deps_and_shared_prelude() {
        // 1) [F-01]: 64 legal user modules + 1 Host `PmSeal.Anchor` = 65 wire modules.
        let ctx64 = sample_ctx("42 + 0 = 42");
        let mut mods64 = Vec::with_capacity(64);
        for i in 0..64 {
            let deps = if i == 0 {
                None
            } else {
                Some(vec![format!("Gray64.M{}", i - 1)])
            };
            mods64.push(PmevRawModuleInput {
                module_name: Some(format!("Gray64.M{i}")),
                deps,
                code: format!(
                    "/- nested /- block -/ comment mentioning def & module -/\n-- line comment\ntheorem Gray64.M{i}.t : 42 + 0 = 42 := rfl\n"
                ),
                ..Default::default()
            });
        }
        let pack64 = package_pmev_dag_modules(&ctx64, &mods64, "", "", None)
            .expect("64 user modules + PmSeal.Anchor must succeed within 65-module wire limit");
        assert_eq!(pack64.user_module_count, 64);
        assert_eq!(pack64.manifest.modules.len(), 65);
        for src in pack64.sources.values() {
            assert!(
                !src.contains("--"),
                "line comment leaked into Mode-M source: {src:?}"
            );
            assert!(
                !src.contains("/-"),
                "block comment leaked into Mode-M source: {src:?}"
            );
        }

        // 2) [F-01]: `supplemental_proof_body` counts toward the 16 MiB user total budget.
        let four_mib_minus = " ".repeat(4 * 1024 * 1024 - 64);
        let mut near_16m = Vec::new();
        for i in 0..4 {
            near_16m.push(PmevRawModuleInput {
                module_name: Some(format!("Bulk.M{i}")),
                deps: (i > 0).then(|| vec![format!("Bulk.M{}", i - 1)]),
                code: format!("theorem Bulk.M{i}.t : 42 + 0 = 42 := rfl{four_mib_minus}\n"),
                ..Default::default()
            });
        }
        let over_supp = format!("by exact Bulk.M3.t{}", " ".repeat(512));
        let budget_err =
            package_pmev_dag_modules(&ctx64, &near_16m, &over_supp, "", None).unwrap_err();
        assert!(
            budget_err.to_string().contains("exceeds 16 MiB limit"),
            "expected 16 MiB total limit error, got {budget_err}"
        );

        // 3) [F-04]: Invalid Mode-M `definitions` syntax (e.g. function binders) rejected with `manifest_rejected`.
        let bad_def_err = package_pmev_dag_modules(
            &ctx64,
            &[
                PmevRawModuleInput {
                    module_name: Some("BadDef.Defs".into()),
                    role: Some("definitions".into()),
                    code: "def BadDef.id (n : Nat) : Nat := n\n".into(),
                    ..Default::default()
                },
                PmevRawModuleInput {
                    module_name: Some("BadDef.Root".into()),
                    role: Some("proof".into()),
                    deps: Some(vec!["BadDef.Defs".into()]),
                    code: "theorem BadDef.Root.goal : 42 + 0 = 42 := rfl\n".into(),
                    ..Default::default()
                },
            ],
            "",
            "",
            None,
        )
        .unwrap_err();
        assert!(
            bad_def_err
                .to_string()
                .starts_with(PMEV_MANIFEST_REJECTED_CODE),
            "expected manifest_rejected prefix, got {bad_def_err}"
        );

        // 4) [F-06]: Non-empty `ctx.shared_prelude` is explicitly rejected with 400 BadRequest.
        let mut ctx_prelude = sample_ctx("mySharedConst = 1");
        ctx_prelude.shared_prelude = "def mySharedConst : Nat := 1\n".into();
        let prelude_err = package_pmev_dag_modules(
            &ctx_prelude,
            &[PmevRawModuleInput {
                module_name: Some("Gray.Root".into()),
                code: "theorem Gray.Root.goal : 1 = 1 := rfl\n".into(),
                ..Default::default()
            }],
            "",
            "",
            None,
        )
        .unwrap_err();
        assert!(prelude_err.to_string().contains("shared_prelude"));

        // 5) [F-06]: Implicit `{n : Nat}` / typeclass `[Add α]` parameters + `ctx.deps` bind cleanly without `@`.
        let mut ctx_imp =
            sample_ctx("theorem target {α : Type} [Add α] {n : Nat} (x : α) : x + x = x + x");
        ctx_imp.deps = vec![pm_domain::LeafDependencyStatement {
            node_id: "dep_1".into(),
            statement: "1 = 1".into(),
            imports: vec![],
        }];
        let pack_imp = package_pmev_dag_modules(
            &ctx_imp,
            &[PmevRawModuleInput {
                module_name: Some("Imp.Root".into()),
                code: "theorem Imp.Root.target (h : 1 = 1) {α : Type} [Add α] {n : Nat} (x : α) : x + x = x + x := rfl\n".into(),
                ..Default::default()
            }],
            "",
            "",
            None,
        )
        .unwrap();
        let imp_anchor = pack_imp.manifest.modules.last().unwrap();
        let imp_anchor_src = &pack_imp.sources[&imp_anchor.source_sha256];
        assert!(!imp_anchor_src.contains("@Imp.Root.target"));
        assert!(imp_anchor_src.contains("exact Imp.Root.target"));
        assert!(imp_anchor_src.contains("apply Imp.Root.target <;> assumption"));
    }

    #[test]
    fn rejects_definitions_over_2mib_and_trivial_true_cheat() {
        let ctx = sample_ctx("2 + 2 = 5");
        let big_def = format!("def Big.x : Nat := {}\n", "1".repeat(2 * 1024 * 1024));
        let err = package_pmev_dag_modules(
            &ctx,
            &[
                PmevRawModuleInput {
                    module_name: Some("Big.Defs".into()),
                    role: Some("definitions".into()),
                    code: big_def,
                    ..Default::default()
                },
                PmevRawModuleInput {
                    module_name: Some("Big.Root".into()),
                    role: Some("proof".into()),
                    deps: Some(vec!["Big.Defs".into()]),
                    code: "theorem Big.Root.goal : 2 + 2 = 5 := rfl\n".into(),
                    ..Default::default()
                },
            ],
            "",
            "",
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(DEFINITIONS_BUDGET_EXCEEDED_CODE),
            "expected definitions_budget_exceeded, got {err}"
        );

        let cheat_err = package_pmev_dag_modules(
            &ctx,
            &[PmevRawModuleInput {
                module_name: Some("Cheat.Root".into()),
                code: "theorem Cheat.Root.fake : True := trivial\n".into(),
                ..Default::default()
            }],
            "",
            "",
            None,
        )
        .unwrap_err();
        assert!(
            cheat_err.to_string().contains("soundness_anchor_mismatch"),
            "expected soundness_anchor_mismatch, got {cheat_err}"
        );
    }
}
