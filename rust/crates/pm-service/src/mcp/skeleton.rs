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

/// Mask Lean `-- ...` line comments and nested `/- ... -/` block comments with ASCII spaces,
/// preserving exact byte offsets and newlines.
pub fn visible_lean_source(source: &str) -> Result<String, DomainError> {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut block_depth: usize = 0;
    let mut in_line_comment = false;

    while i < bytes.len() {
        if in_line_comment {
            if bytes[i] == b'\n' {
                in_line_comment = false;
                out.push(b'\n');
            } else {
                out.push(b' ');
            }
            i += 1;
            continue;
        }
        if block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'-' {
                block_depth += 1;
                out.extend_from_slice(b"  ");
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                out.extend_from_slice(b"  ");
                i += 2;
                continue;
            }
            out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            in_line_comment = true;
            out.extend_from_slice(b"  ");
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
            out.extend_from_slice(b"  ");
            i += 2;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }

    if block_depth > 0 {
        return Err(DomainError::BadRequest(
            "unbalanced comment in skeleton".into(),
        ));
    }
    String::from_utf8(out).map_err(|_| DomainError::BadRequest("invalid UTF-8 in skeleton".into()))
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

    let visible = visible_lean_source(skeleton_proof)?;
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
        if !match_keyword_at(&visible, have_pos, "have") {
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
            find_outer_assignment(&visible, have_pos, after_colon)
        else {
            continue;
        };
        let Some((had_by, sorry_start, sorry_end)) = match_sorry_rhs(&visible, assign_end) else {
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

        let statement = visible[after_colon..assign_start].trim();
        if statement.is_empty() {
            return Err(DomainError::BadRequest(
                "empty skeleton hole proposition".into(),
            ));
        }
        let node_id = format!("{id_prefix}_{}", children.len() + 1);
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

    Ok(ExpandedSkeleton { children, glue })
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

    let visible = visible_lean_source(code)
        .map_err(|_| DomainError::BadRequest(format!("{name}: unbalanced comment in fragment")))?;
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

    let mut depth: i32 = 0;
    let mut previous: Option<&str> = None;
    let mut previous_end: usize = 0;
    let mut pos: usize = 0;

    while pos < visible.len() {
        let Some(ch) = visible[pos..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            pos += ch.len_utf8();
            continue;
        }
        let token_start = pos;
        if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '\'') {
            pos += ch.len_utf8();
            while let Some(next_ch) = visible[pos..].chars().next() {
                if next_ch.is_alphanumeric() || matches!(next_ch, '_' | '.' | '\'') {
                    pos += next_ch.len_utf8();
                } else {
                    break;
                }
            }
        } else {
            pos += ch.len_utf8();
        }
        let word = &visible[token_start..pos];

        if matches!(previous, Some("namespace") | Some("end"))
            && (word == "ProofMesh" || word.starts_with("ProofMesh."))
        {
            return Err(DomainError::BadRequest(format!(
                "{name}: reserved ProofMesh identifier in fragment"
            )));
        }

        if matches!(word, "namespace" | "section" | "mutual") {
            let allowed_prev = matches!(
                previous,
                None | Some(";") | Some("noncomputable") | Some("public")
            );
            if !allowed_prev && !visible[previous_end..token_start].contains('\n') {
                return Err(DomainError::BadRequest(format!(
                    "{name}: block opener must start a command in fragment"
                )));
            }
            depth += 1;
        } else if word == "end" {
            depth -= 1;
            if depth < 0 {
                return Err(DomainError::BadRequest(format!(
                    "{name}: unbalanced 'end' escapes enclosing scope"
                )));
            }
        } else if word == "export"
            || (word == "instance" && !instance_is_local_scoped(&visible, token_start))
        {
            return Err(DomainError::BadRequest(format!(
                "{name}: global instance or export in fragment"
            )));
        }

        previous = Some(word);
        previous_end = pos;
    }

    if depth != 0 {
        return Err(DomainError::BadRequest(format!(
            "{name}: unclosed section/namespace/mutual block in fragment"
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
mod tests {
    use super::expand_skeleton;

    #[test]
    fn skeleton_accepts_hard_default_difficulty() {
        let expanded = expand_skeleton(
            "theorem demo : True := by\n  have h : True := by sorry\n  exact h",
            "hard",
            &[],
            "micro_test",
        )
        .unwrap();
        assert_eq!(expanded.children.len(), 1);
        assert_eq!(expanded.children[0].difficulty, "hard");
        assert!(!expanded.glue.contains("sorry"));
    }

    #[test]
    fn skeleton_rejects_unknown_default_difficulty() {
        let result = expand_skeleton("have h : True := by sorry", "expert", &[], "micro_test");
        assert!(result.is_err());
    }
}
