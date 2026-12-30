//! Pure-Rust Lean `have`-hole skeleton expander aligned with `proofmesh/skeleton.py`.
//!
//! Extracts 1..=8 named `have <name> : <prop> := [by] sorry` holes into closed
//! `ChildNodeSpec` definitions and rewrites only each hole's `sorry` placeholder
//! into `[exact ]<child_node_id>`, preserving comments and layout.

use pm_domain::{ChildNodeSpec, DomainError};
use std::collections::BTreeSet;

mod lexer;
mod scope;
#[cfg(test)]
mod tests;

pub use lexer::{contains_placeholder_token, mask_lean_comments_and_strings, visible_lean_source};
pub(crate) use scope::visible_token_texts;
pub use scope::{check_multi_file_fragment, check_scoped_fragment};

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

pub(super) const DECL_KEYWORDS: &[&str] = &[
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

pub(super) const MAX_SCOPE_FRAMES: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedSkeleton {
    pub children: Vec<ChildNodeSpec>,
    pub glue: String,
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '\'' | '!' | '?')
}

fn is_ident_boundary_char(ch: char) -> bool {
    is_ident_continue(ch) || ch == '.'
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

/// Lean 4 `FileMap.toPosition` counts every Unicode scalar value — including
/// `\t` — as exactly 1 column (never 8-column tab stops).
fn lean_column_width(s: &str) -> usize {
    s.chars().count()
}

fn line_indent_at(text: &str, pos: usize) -> usize {
    let line_start = text[..pos].rfind('\n').map_or(0, |idx| idx + 1);
    lean_column_width(&text[line_start..pos])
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
                        let next_indent = lean_column_width(&rest[..ws_len]);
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

    let visible_src = visible_lean_source(skeleton_proof)?;
    let masked_code = lexer::mask_lean_comments_and_strings_bytes(skeleton_proof)?;
    let visible = &masked_code;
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
        let statement = visible_src[after_colon..assign_start].trim();
        if statement.is_empty() {
            return Err(DomainError::BadRequest(
                "empty skeleton hole proposition".into(),
            ));
        }
        check_child_statement_attributes(raw_statement, "child statement")?;
        let node_id = format!("{id_prefix}_{}", children.len() + 1);
        if contains_ident_token(&masked_code, &node_id)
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
    let glue_code = lexer::mask_lean_comments_and_strings_bytes(&glue)?;
    if contains_ident_token(&glue_code, "admit") {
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
