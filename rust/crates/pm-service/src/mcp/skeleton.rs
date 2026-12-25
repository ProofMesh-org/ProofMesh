//! Pure-Rust Lean `have`-hole skeleton expander aligned with `proofmesh/skeleton.py`.
//!
//! Extracts 1..=8 named `have <name> : <prop> := [by] sorry` holes into closed
//! `ChildNodeSpec` definitions and rewrites only each hole's `sorry` placeholder
//! into `[exact ]<child_node_id>`, preserving comments and layout.

use pm_domain::{ChildNodeSpec, DomainError};
use std::collections::BTreeSet;

pub(super) const MAX_SKELETON_BYTES: usize = 256 * 1024;
pub(super) const MAX_PROOF_BYTES: usize = 2 * 1024 * 1024;

const LEAN_KEYWORDS: &[&str] = &[
    "_",
    "by",
    "have",
    "let",
    "in",
    "fun",
    "theorem",
    "def",
    "example",
    "match",
    "with",
    "if",
    "then",
    "else",
    "do",
    "for",
    "return",
    "where",
    "end",
    "namespace",
    "section",
    "variable",
    "forall",
    "sorry",
    "admit",
];

const DECL_KEYWORDS: &[&str] = &[
    "def",
    "abbrev",
    "theorem",
    "lemma",
    "instance",
    "structure",
    "inductive",
    "class",
    "open",
    "export",
    "protected",
    "mutual",
    "private",
    "scoped",
    "local",
    "noncomputable",
    "namespace",
    "section",
    "end",
    "example",
    "deriving",
    "universe",
];

const MAX_SCOPE_FRAMES: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedSkeleton {
    pub children: Vec<ChildNodeSpec>,
    pub glue: String,
}

struct Scanned<'a> {
    quoted_names: Vec<&'a str>,
    visible: String,
    code: String,
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '\'' | '!' | '?')
}

fn is_ident_boundary_char(ch: char) -> bool {
    is_ident_continue(ch) || ch == '.'
}

fn is_valid_scope_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.split('.').all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
                && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '\''))
        })
}

fn char_literal_len(text: &str) -> usize {
    let b = text.as_bytes();
    if b.first() != Some(&b'\'') {
        return 0;
    }
    let Some(first) = text[1..].chars().next() else {
        return 0;
    };
    if first == '\\' {
        match b.get(2) {
            Some(&b'x')
                if b.get(3).is_some_and(u8::is_ascii_hexdigit)
                    && b.get(4).is_some_and(u8::is_ascii_hexdigit)
                    && b.get(5) == Some(&b'\'') =>
            {
                6
            }
            Some(&b'u')
                if b.get(3..7)
                    .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit))
                    && b.get(7) == Some(&b'\'') =>
            {
                8
            }
            Some(&c) if c != b'\n' && b.get(3) == Some(&b'\'') => 4,
            _ => 0,
        }
    } else if first == '\'' || first == '\n' {
        0
    } else {
        let end = 1 + first.len_utf8();
        if b.get(end) == Some(&b'\'') {
            end + 1
        } else {
            0
        }
    }
}

fn literal_len(source: &str, pos: usize) -> Result<usize, DomainError> {
    let text = &source[pos..];
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return Ok(0);
    }
    let previous = source[..pos].chars().next_back();
    let boundary = !previous.is_some_and(is_ident_continue);

    // Lean 4 raw string literal `r#+"..."#+` requires at least one `#`.
    if bytes[0] == b'r' && boundary {
        let mut hashes = 0usize;
        while bytes.get(1 + hashes) == Some(&b'#') {
            hashes += 1;
        }
        if hashes >= 1 && bytes.get(1 + hashes) == Some(&b'"') {
            let mut close = String::with_capacity(1 + hashes);
            close.push('"');
            for _ in 0..hashes {
                close.push('#');
            }
            let body_start = 2 + hashes;
            let Some(rel) = text[body_start..].find(&close) else {
                return Err(DomainError::BadRequest(
                    "unterminated string or identifier literal in fragment".into(),
                ));
            };
            return Ok(body_start + rel + close.len());
        }
    }

    if text.starts_with('«') {
        let body_start = '«'.len_utf8();
        let Some(rel) = text[body_start..].find('»') else {
            return Err(DomainError::BadRequest(
                "unterminated string or identifier literal in fragment".into(),
            ));
        };
        return Ok(body_start + rel + '»'.len_utf8());
    }

    match bytes[0] {
        b'\'' if boundary => return Ok(char_literal_len(text)),
        b'"' if previous == Some('!') => {
            return Err(DomainError::BadRequest(
                "interpolated strings are unsupported in offline plans".into(),
            ));
        }
        b'"' => {
            let mut idx = 1usize;
            while idx < text.len() {
                let ch = text[idx..].chars().next().expect("valid utf8");
                if ch == '\\' {
                    idx += 1;
                    let Some(escaped) = text[idx..].chars().next() else {
                        return Err(DomainError::BadRequest(
                            "unterminated string or identifier literal in fragment".into(),
                        ));
                    };
                    idx += escaped.len_utf8();
                    continue;
                }
                idx += ch.len_utf8();
                if ch == '"' {
                    return Ok(idx);
                }
            }
            return Err(DomainError::BadRequest(
                "unterminated string or identifier literal in fragment".into(),
            ));
        }
        _ => {}
    }
    Ok(0)
}

/// Scan Lean source matching Lean 4 `Basic.lean:578-585` block comment nesting
/// (depth-0 `/-` always consumes the 3rd character before entering depth 1).
/// `visible` masks comments to ASCII spaces while preserving literals;
/// `code` additionally masks string/raw-string/char/guillemet literals to `'@'`.
/// Both outputs preserve exact UTF-8 byte offsets and newline positions.
fn scan(source: &str) -> Result<Scanned<'_>, DomainError> {
    let bytes = source.as_bytes();
    let mut quoted_names = Vec::new();
    let mut visible = Vec::with_capacity(bytes.len());
    let mut code = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut block_depth: usize = 0;
    let mut in_line_comment = false;

    while i < bytes.len() {
        if in_line_comment {
            if bytes[i] == b'\n' {
                in_line_comment = false;
                visible.push(b'\n');
                code.push(b'\n');
            } else {
                visible.push(b' ');
                code.push(b' ');
            }
            i += 1;
            continue;
        }
        if block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'-' {
                block_depth += 1;
                visible.extend_from_slice(b"  ");
                code.extend_from_slice(b"  ");
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                visible.extend_from_slice(b"  ");
                code.extend_from_slice(b"  ");
                i += 2;
                continue;
            }
            let out = if bytes[i] == b'\n' { b'\n' } else { b' ' };
            visible.push(out);
            code.push(out);
            i += 1;
            continue;
        }
        let lit = literal_len(source, i)?;
        if lit > 0 {
            if source[i..].starts_with('«') {
                quoted_names.push(&source[i + '«'.len_utf8()..i + lit - '»'.len_utf8()]);
            }
            let slice = &bytes[i..i + lit];
            visible.extend_from_slice(slice);
            for &b in slice {
                code.push(if b == b'\n' { b'\n' } else { b'@' });
            }
            i += lit;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            in_line_comment = true;
            visible.extend_from_slice(b"  ");
            code.extend_from_slice(b"  ");
            i += 2;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'/' {
            return Err(DomainError::BadRequest(
                "unbalanced comment in skeleton".into(),
            ));
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'-' {
            block_depth = 1;
            visible.extend_from_slice(b"  ");
            code.extend_from_slice(b"  ");
            i += 2;
            let Some(third) = source[i..].chars().next() else {
                return Err(DomainError::BadRequest(
                    "unbalanced comment in skeleton".into(),
                ));
            };
            if third == '\n' {
                visible.push(b'\n');
                code.push(b'\n');
            } else {
                for _ in 0..third.len_utf8() {
                    visible.push(b' ');
                    code.push(b' ');
                }
            }
            i += third.len_utf8();
            continue;
        }
        let ch = source[i..].chars().next().expect("valid utf8");
        let len = ch.len_utf8();
        visible.extend_from_slice(&bytes[i..i + len]);
        code.extend_from_slice(&bytes[i..i + len]);
        i += len;
    }

    if block_depth > 0 {
        return Err(DomainError::BadRequest(
            "unbalanced comment in skeleton".into(),
        ));
    }
    let visible = String::from_utf8(visible)
        .map_err(|_| DomainError::BadRequest("invalid UTF-8 in skeleton".into()))?;
    let code = String::from_utf8(code)
        .map_err(|_| DomainError::BadRequest("invalid UTF-8 in skeleton".into()))?;
    Ok(Scanned {
        quoted_names,
        visible,
        code,
    })
}

/// Mask Lean `-- ...` line comments and nested `/- ... -/` block comments with ASCII spaces,
/// preserving exact byte offsets and newlines.
pub fn visible_lean_source(source: &str) -> Result<String, DomainError> {
    scan(source).map(|s| s.visible)
}

/// Detect unregistered placeholder tokens (`sorry`, `admit`, `sorryAx`) outside
/// Lean comments and string/char literals, while also checking guillemet-quoted
/// identifiers (`«sorry»`, `«admit»`, `«sorryAx»`).
pub fn contains_placeholder_token(source: &str) -> Result<bool, DomainError> {
    let scanned = scan(source)?;
    Ok(scanned
        .code
        .split(|c: char| !is_ident_continue(c))
        .chain(scanned.quoted_names.iter().copied())
        .any(|tok| matches!(tok, "sorry" | "admit" | "sorryAx")))
}

fn contains_ident_token(text: &str, token: &str) -> bool {
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(token) {
        let abs = pos + rel;
        if match_keyword_at(text, abs, token) {
            return true;
        }
        pos = abs + token.len();
    }
    false
}

fn match_keyword_at(text: &str, pos: usize, kw: &str) -> bool {
    if !text[pos..].starts_with(kw) {
        return false;
    }
    if text[..pos]
        .chars()
        .next_back()
        .is_some_and(is_ident_boundary_char)
    {
        return false;
    }
    if text[pos + kw.len()..]
        .chars()
        .next()
        .is_some_and(is_ident_boundary_char)
    {
        return false;
    }
    true
}

fn tab_width(s: &str) -> usize {
    s.chars().fold(0usize, |col, ch| {
        if ch == '\t' {
            (col / 8 + 1) * 8
        } else {
            col + 1
        }
    })
}

fn line_indent_at(text: &str, pos: usize) -> usize {
    let line_start = text[..pos].rfind('\n').map_or(0, |idx| idx + 1);
    tab_width(&text[line_start..pos])
}

/// Find the outer `:=` belonging to a `have` header starting at `have_pos` whose `:` ends at
/// `after_colon`. Returns `(assign_start, assign_end)`.
fn find_outer_assignment(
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
                        let next_indent = tab_width(&rest[..ws_len]);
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
fn match_sorry_rhs(code: &str, assign_end: usize) -> Option<(bool, usize, usize)> {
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

/// Expand a Lean skeleton proof into closed child specifications and strict glue proof.
pub fn expand_skeleton(
    skeleton_proof: &str,
    default_difficulty: &str,
    imports: &[String],
    id_prefix: &str,
) -> Result<ExpandedSkeleton, DomainError> {
    if !matches!(default_difficulty, "hard" | "chore" | "normal") {
        return Err(DomainError::BadRequest(
            "default_difficulty must be hard, normal, or chore".into(),
        ));
    }
    if skeleton_proof.trim().is_empty() || skeleton_proof.len() > MAX_SKELETON_BYTES {
        return Err(DomainError::BadRequest(
            "skeleton_proof must be a non-empty bounded Lean term".into(),
        ));
    }
    if skeleton_proof.contains('"') || skeleton_proof.contains('«') || skeleton_proof.contains('»')
    {
        return Err(DomainError::BadRequest(
            "strings and quoted identifiers are forbidden in a skeleton".into(),
        ));
    }

    let scanned = scan(skeleton_proof)?;
    let visible = &scanned.code;
    let mut children = Vec::new();
    let mut seen_names = BTreeSet::new();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();

    let mut pos = 0;
    while pos < visible.len() {
        let Some(rel) = visible[pos..].find("have") else {
            break;
        };
        let have_pos = pos + rel;
        pos = have_pos + 4;
        if !match_keyword_at(visible, have_pos, "have") {
            continue;
        }
        // Expect whitespace + identifier + optional whitespace + ':' (not ':=').
        let mut cursor = have_pos + 4;
        let ws_start = cursor;
        while let Some(ch) = visible[cursor..].chars().next() {
            if ch.is_whitespace() {
                cursor += ch.len_utf8();
            } else {
                break;
            }
        }
        if cursor == ws_start {
            continue;
        }
        let name_start = cursor;
        let Some(first_ch) = visible[cursor..].chars().next() else {
            continue;
        };
        if !(first_ch.is_alphabetic() || first_ch == '_') {
            continue;
        }
        cursor += first_ch.len_utf8();
        while let Some(ch) = visible[cursor..].chars().next() {
            if is_ident_continue(ch) {
                cursor += ch.len_utf8();
            } else {
                break;
            }
        }
        let name = &visible[name_start..cursor];
        while let Some(ch) = visible[cursor..].chars().next() {
            if ch.is_whitespace() {
                cursor += ch.len_utf8();
            } else {
                break;
            }
        }
        if !visible[cursor..].starts_with(':') || visible[cursor..].starts_with(":=") {
            continue;
        }
        let after_colon = cursor + 1;
        let Some((assign_start, assign_end)) =
            find_outer_assignment(visible, have_pos, after_colon)
        else {
            continue;
        };
        let Some((had_by, sorry_start, sorry_end)) = match_sorry_rhs(visible, assign_end) else {
            continue;
        };

        if LEAN_KEYWORDS.contains(&name) || !seen_names.insert(name.to_string()) {
            return Err(DomainError::BadRequest(format!(
                "reserved or duplicate skeleton hole name: {name}"
            )));
        }
        if children.len() >= 8 {
            return Err(DomainError::BadRequest(
                "a skeleton requires 1 to 8 holes".into(),
            ));
        }

        let raw_statement = &skeleton_proof[after_colon..assign_start];
        let statement = scanned.visible[after_colon..assign_start].trim();
        if statement.is_empty() {
            return Err(DomainError::BadRequest(
                "empty skeleton hole proposition".into(),
            ));
        }
        check_child_statement_attributes(raw_statement, "child statement")?;
        let node_id = format!("{id_prefix}_{}", children.len() + 1);
        if contains_ident_token(&scanned.code, &node_id)
            || scanned.quoted_names.iter().any(|&q| q == node_id)
            || imports
                .iter()
                .flat_map(|imp| imp.split('.'))
                .any(|seg| seg == node_id)
        {
            return Err(DomainError::BadRequest(format!(
                "generated skeleton child id {node_id} collides with skeleton text or imports"
            )));
        }
        children.push(ChildNodeSpec {
            node_id: node_id.clone(),
            hole_name: Some(name.to_string()),
            statement: statement.to_string(),
            imports: imports.to_vec(),
            depends_on: Vec::new(),
            difficulty: default_difficulty.to_string(),
            min_tier: None,
            preferred_tier: None,
            hypothesis_changes: Vec::new(),
            planner_guidance: String::new(),
        });
        let repl = if had_by {
            format!("exact {node_id}")
        } else {
            node_id
        };
        replacements.push((sorry_start, sorry_end, repl));
        pos = sorry_end;
    }

    if children.is_empty() {
        return Err(DomainError::BadRequest(
            "a skeleton requires 1 to 8 named have holes".into(),
        ));
    }

    let mut glue = String::with_capacity(skeleton_proof.len() + replacements.len() * 24);
    let mut prev = 0;
    for (start, end, repl) in replacements {
        glue.push_str(&skeleton_proof[prev..start]);
        glue.push_str(&repl);
        prev = end;
    }
    glue.push_str(&skeleton_proof[prev..]);

    if glue.contains("sorry") {
        return Err(DomainError::BadRequest(
            "unexpected sorry outside a skeleton hole (including comments)".into(),
        ));
    }
    let glue_scanned = scan(&glue)?;
    if contains_ident_token(&glue_scanned.code, "admit") {
        return Err(DomainError::BadRequest(
            "unexpected admit outside a skeleton hole".into(),
        ));
    }

    Ok(ExpandedSkeleton { children, glue })
}

/// Reject Lean attributes (such as `@[simp]` or `@[inline]`) on newly submitted
/// child propositions without mutating stored `ctx.statement`/`dep.statement`
/// (`NB-J2-01`).
pub fn check_child_statement_attributes(stmt: &str, label: &str) -> Result<(), DomainError> {
    if stmt.contains("@[") {
        return Err(DomainError::BadRequest(format!(
            "{label} cannot contain Lean attributes (`@[...]`); move attributes into helpers or proof body"
        )));
    }
    Ok(())
}

fn tokenize_line(line: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut pos = 0;
    while pos < line.len() {
        let Some(ch) = line[pos..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            pos += ch.len_utf8();
            continue;
        }
        let start = pos;
        if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '\'') {
            pos += ch.len_utf8();
            while let Some(next_ch) = line[pos..].chars().next() {
                if next_ch.is_alphanumeric() || matches!(next_ch, '_' | '.' | '\'') {
                    pos += next_ch.len_utf8();
                } else {
                    break;
                }
            }
        } else {
            pos += ch.len_utf8();
        }
        tokens.push(&line[start..pos]);
    }
    tokens
}

fn is_reserved_proofmesh_scope(scope: &str) -> bool {
    scope == "ProofMesh" || scope.starts_with("ProofMesh.")
}

/// Validate a member-supplied Lean fragment (`proof_body`, `helpers`, `glue_proof`,
/// `shared_prelude`, `child.statement`) for size, comment/literal balance,
/// comment-only emptiness, reserved ProofMesh identifiers, frame-stack block
/// scoping aligned with `pm-executor/src/scope.rs`, and forbidden modifiers.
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

    let scanned = scan(code).map_err(|_| {
        DomainError::BadRequest(format!("{name}: unbalanced comment or literal in fragment"))
    })?;
    if !allow_empty && scanned.visible.trim().is_empty() {
        return Err(DomainError::BadRequest(format!(
            "{name}: fragment must not be comment-only"
        )));
    }
    if [
        "ProofMeshHelpers",
        "ProofMesh.Node_",
        "proofMeshRootFrozenContract",
    ]
    .iter()
    .any(|reserved| scanned.visible.contains(reserved))
    {
        return Err(DomainError::BadRequest(format!(
            "{name}: reserved ProofMesh identifier in fragment"
        )));
    }
    if scanned.quoted_names.iter().any(|word| {
        word.split('.')
            .any(|seg| seg.starts_with("proofMeshExecutorExpectedType"))
    }) {
        return Err(DomainError::BadRequest(format!(
            "{name}: reserved executor identifier in fragment"
        )));
    }

    let mut stack: Vec<(&str, bool)> = Vec::new();
    for line in scanned.code.lines() {
        let tokens = tokenize_line(line);
        if tokens.is_empty() {
            continue;
        }
        let allowed_instance_head =
            if tokens.first() == Some(&"local") && tokens.get(1) == Some(&"instance") {
                Some(1)
            } else if matches!(
                (tokens.first(), tokens.get(1), tokens.get(2)),
                (Some(&"local"), Some(&"noncomputable"), Some(&"instance"))
                    | (Some(&"noncomputable"), Some(&"local"), Some(&"instance"))
            ) {
                Some(2)
            } else {
                None
            };

        for (idx, &word) in tokens.iter().enumerate() {
            if word.starts_with("proofMeshExecutorExpectedType")
                || word
                    .split('.')
                    .any(|seg| seg.starts_with("proofMeshExecutorExpectedType"))
            {
                return Err(DomainError::BadRequest(format!(
                    "{name}: reserved executor identifier `{word}` in fragment"
                )));
            }
            match word {
                "private" | "mutual" | "protected" | "export" => {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: `{word}` is forbidden under external Lean verification"
                    )));
                }
                "scoped" if !(idx > 0 && tokens[idx - 1] == "open") => {
                    return Err(DomainError::BadRequest(format!(
                        "{name}: only `open scoped` is allowed, not standalone `scoped`"
                    )));
                }
                "instance" => {
                    if allowed_instance_head != Some(idx)
                        || tokens[idx + 1..].iter().any(|t| DECL_KEYWORDS.contains(t))
                    {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: only standalone `local instance` is allowed, not global `instance`"
                        )));
                    }
                }
                "section" | "namespace" => {
                    if idx != 0 {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: `{word}` must start a command line in fragment"
                        )));
                    }
                    if tokens.len() > 2 {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: trailing tokens after `{word}` header in fragment"
                        )));
                    }
                    if stack.len() >= MAX_SCOPE_FRAMES {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: scope nesting depth exceeds maximum"
                        )));
                    }
                    let frame_name = tokens.get(1).copied();
                    if word == "namespace" && frame_name.is_none() {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: `namespace` requires a name in fragment"
                        )));
                    }
                    if let Some(frame) = frame_name {
                        if is_reserved_proofmesh_scope(frame) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: reserved ProofMesh identifier in fragment"
                            )));
                        }
                        if !is_valid_scope_name(frame) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: invalid `{word}` name `{frame}` in fragment"
                            )));
                        }
                    }
                    stack.push((frame_name.unwrap_or(""), word == "namespace"));
                }
                "end" => {
                    if idx != 0 {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: `end` must start a command line in fragment"
                        )));
                    }
                    if tokens.len() > 2 {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: trailing tokens after `end` in fragment"
                        )));
                    }
                    let end_name = tokens.get(1).copied();
                    if let Some(end_n) = end_name {
                        if is_reserved_proofmesh_scope(end_n) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: reserved ProofMesh identifier in fragment"
                            )));
                        }
                        if !is_valid_scope_name(end_n) {
                            return Err(DomainError::BadRequest(format!(
                                "{name}: invalid `end` name `{end_n}` in fragment"
                            )));
                        }
                    }
                    let Some((frame_name, _)) = stack.pop() else {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: unbalanced 'end' escapes enclosing scope"
                        )));
                    };
                    if end_name.is_some_and(|n| n != frame_name) {
                        return Err(DomainError::BadRequest(format!(
                            "{name}: mismatched `end` target in fragment"
                        )));
                    }
                }
                _ => {}
            }
        }
    }

    if !stack.is_empty() {
        return Err(DomainError::BadRequest(format!(
            "{name}: unclosed section/namespace block in fragment"
        )));
    }
    Ok(())
}

/// Validate and deduplicate Lean module names strictly matching
/// `^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*$` (`proofmesh/service.py::module_names`).
pub fn validate_module_names(values: &[String]) -> Result<Vec<String>, DomainError> {
    let mut unique = BTreeSet::new();
    for raw in values {
        if raw.is_empty()
            || !raw.split('.').all(|seg| {
                let mut chars = seg.chars();
                chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        {
            return Err(DomainError::BadRequest("invalid imports".into()));
        }
        unique.insert(raw.clone());
    }
    Ok(unique.into_iter().collect())
}

#[cfg(test)]
mod tests;
