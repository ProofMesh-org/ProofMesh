//! Lean fragment safety checks for the legacy v3 proof-submission boundary.
//!
//! Skeleton expansion and dependency planning moved to ProofMesh-Bench-Lean4;
//! this module only keeps the validation still required before a v3 proof
//! delivery is stored.
use pm_domain::DomainError;
use std::collections::BTreeSet;

pub(super) const MAX_PROOF_BYTES: usize = 2 * 1024 * 1024;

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
/// forbidden global `export` / non-`local` `instance` declarations.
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
/// `^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*$`.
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
