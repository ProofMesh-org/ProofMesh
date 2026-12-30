use super::holes::{find_outer_assignment, match_sorry_rhs};
use super::{
    check_child_statement_attributes, contains_ident_token, is_ident_continue, lexer,
    match_keyword_at, visible_lean_source, ExpandedSkeleton, MAX_SKELETON_BYTES,
};
use pm_domain::{ChildNodeSpec, DomainError};
use std::collections::BTreeSet;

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
