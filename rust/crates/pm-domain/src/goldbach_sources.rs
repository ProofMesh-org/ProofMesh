//! Deterministic packaging for an already verified Lean merge. This never
//! authorizes a submission, edits the checkout or invokes a compiler.
use std::collections::BTreeSet;

pub const FILE_LIMIT: usize = 128 * 1024;
pub const TOTAL_LIMIT: usize = 16 * 1024 * 1024;
pub const COUNT_LIMIT: usize = 128;
const CERT_LIMIT: usize = 2 * 1024 * 1024;
#[derive(Debug, PartialEq, Eq)]
pub enum BundleError {
    Target,
    Format,
    CertificateSize,
    Shape,
    Prelude,
    NodeSize,
    RootSize,
    Budget,
}
use BundleError::*;

fn ident(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Preserve byte offsets even for non-ASCII comments. Never treat a delimiter
/// in a nested comment, string or quoted identifier as a section boundary.
fn mask(text: &str, literals: bool) -> Result<String, BundleError> {
    let raw = text.as_bytes();
    let mut out = raw.to_vec();
    let mut i = 0;
    while i < raw.len() {
        let start = i;
        let rest = &text[i..];
        if rest.starts_with("--") {
            i += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/-") {
            let mut depth = 1;
            i += 2;
            while depth > 0 {
                if i == raw.len() {
                    return Err(Shape);
                }
                if raw[i..].starts_with(b"/-") {
                    depth += 1;
                    i += 2;
                } else if raw[i..].starts_with(b"-/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if rest.starts_with("-/") {
            return Err(Shape);
        } else if !literals {
            i += rest.chars().next().unwrap().len_utf8();
            continue;
        } else if rest.starts_with('«') {
            i += rest.find('»').ok_or(Shape)? + '»'.len_utf8();
        } else if rest.starts_with('r')
            && rest[1..].trim_start_matches('#').starts_with('"')
            && !text[..i].ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '\''))
        {
            let n = rest.find('"').ok_or(Shape)?;
            if n > 128 {
                return Err(Shape);
            }
            let close = format!("\"{}", &rest[1..n]);
            i += n + 1;
            i += text[i..].find(&close).ok_or(Shape)? + close.len();
        } else if raw[i] == b'"' {
            i += 1;
            loop {
                match raw.get(i) {
                    None => return Err(Shape),
                    Some(b'"') => {
                        i += 1;
                        break;
                    }
                    Some(b'\\') => i += 2,
                    _ => i += 1,
                }
            }
        } else if raw[i] == b'\''
            && !text[..i].ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '\''))
        {
            let mut literal = rest[1..].chars();
            let payload = match literal.next() {
                Some('\\') => literal.next(),
                Some('\'') => None,
                other => other,
            };
            if payload.is_some_and(|p| p != '\n') && literal.next() == Some('\'') {
                i = text.len() - literal.as_str().len();
            } else {
                i += 1;
                continue;
            }
        } else {
            i += rest.chars().next().unwrap().len_utf8();
            continue;
        }
        for c in &mut out[start..i] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    }
    String::from_utf8(out).map_err(|_| Shape)
}
fn theorem(body: &str, name: &str) -> bool {
    let prefix = format!("theorem {name}");
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        if let Some(rest) = body[offset..].strip_prefix(&prefix) {
            if rest.trim_start().starts_with(':') {
                return true;
            }
        }
        offset += line.len();
    }
    false
}
fn contains_word(text: &str, word: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(pos, _)| {
        !text[..pos].ends_with(is_word) && !text[pos + word.len()..].starts_with(is_word)
    })
}
fn nested_namespace(body: &str) -> bool {
    body.lines()
        .any(|s| s.starts_with("namespace ProofMesh.Node_") || s.starts_with("end ProofMesh.Node_"))
}
fn indented(body: &str) -> bool {
    !body.is_empty() && body.lines().all(|s| s.is_empty() || s.starts_with("  "))
}

/// Helper files are returned in build order, followed by the entry module.
pub fn submission_sources(
    target: &str,
    source: &str,
    format: &str,
) -> Result<Vec<(String, String)>, BundleError> {
    let prefix = target.strip_suffix(".lean").ok_or(Target)?;
    let path = prefix.strip_prefix("lean/").ok_or(Target)?;
    if !path.split('/').all(ident) {
        return Err(Target);
    }
    let limit = match format {
        "source" | "lean" => FILE_LIMIT,
        "kproof" => CERT_LIMIT,
        _ => return Err(Format),
    };
    if source.len() <= limit {
        return Ok(vec![(target.into(), source.into())]);
    }
    if format == "kproof" {
        return Err(CertificateSize);
    }
    if source.len() > TOTAL_LIMIT {
        return Err(Budget);
    }
    let module = path.replace('/', ".");
    if !super::goldbach_gap::valid_module(&module) {
        return Err(Target);
    }
    let visible = mask(source, true)?;
    let mut start = 0;
    for line in visible.split_inclusive('\n') {
        if !line
            .strip_prefix("import ")
            .and_then(|s| s.strip_suffix('\n'))
            .is_some_and(|name| name.split('.').all(ident))
        {
            break;
        }
        start += line.len();
    }
    let imports = &source[..start];
    let marker = "section\nprivate abbrev proofMeshRootFrozenContract";
    let contract = visible[start..].find(marker).ok_or(Shape)? + start;
    let prelude = mask(&source[start..contract], false)?;
    let prelude = prelude.trim();
    if !prelude.is_empty()
        && !prelude
            .strip_prefix("section\nnamespace ProofMesh.Shared\n")
            .and_then(|s| s.strip_suffix("end ProofMesh.Shared\nend"))
            .is_some_and(|s| s.trim().is_empty())
    {
        return Err(Prelude);
    }
    let rest = &visible[contract + marker.len()..];
    let body = if let Some(s) = rest.strip_prefix(" : Prop :=\n") {
        s
    } else {
        let (witness, body) = rest
            .strip_prefix(" (witness : (\n")
            .and_then(|s| s.split_once(") → True := fun _ => True.intro) : Prop :=\n"))
            .ok_or(Shape)?;
        if !witness.ends_with('\n') || !indented(witness) {
            return Err(Shape);
        }
        body
    };
    let (frozen, remaining) = body.split_once("\nend\n\n").ok_or(Shape)?;
    if !indented(frozen) {
        return Err(Shape);
    }
    let contract_end = source.len() - remaining.len();
    let mut pos = contract_end;
    let mut names = BTreeSet::new();
    let mut files = Vec::new();
    let mut part = imports.to_owned();
    while let Some(rest) = visible[pos..].strip_prefix("section\nnamespace ProofMesh.Node_") {
        let (name, commands) = rest.split_once('\n').ok_or(Shape)?;
        if !ident(name) || !names.insert(name) {
            return Err(Shape);
        }
        let closing = format!("\nend ProofMesh.Node_{name}\nend\n\n");
        let (commands, tail) = commands.split_once(&closing).ok_or(Shape)?;
        if !theorem(commands, "goal")
            || nested_namespace(commands)
            || contains_word(commands, "proofMeshRootFrozenContract")
        {
            return Err(Shape);
        }
        let end = source.len() - tail.len();
        let node = &source[pos..end];
        if part.len() + node.len() > FILE_LIMIT {
            if names.len() == 1 {
                return Err(NodeSize);
            }
            let n = files.len() + 1;
            if n >= COUNT_LIMIT - 1 {
                return Err(Budget);
            }
            files.push((format!("{prefix}/Part{n}.lean"), part));
            part = format!("import {module}.Part{n}\n\n");
        }
        if part.len() + node.len() > FILE_LIMIT {
            return Err(NodeSize);
        }
        part.push_str(node);
        pos = end;
    }
    let root = &visible[pos..];
    if names.is_empty()
        || !root.starts_with("section\n")
        || !theorem(root, &module)
        || nested_namespace(root)
        || !root.trim_end().ends_with(&format!(
            "\nend\n\nexample : proofMeshRootFrozenContract := @{module}"
        ))
    {
        return Err(Shape);
    }
    let n = files.len() + 1;
    files.push((format!("{prefix}/Part{n}.lean"), part));
    let entry = format!(
        "{imports}import {module}.Part{n}\n{}{}",
        &source[start..contract_end],
        &source[pos..]
    );
    if entry.len() > FILE_LIMIT {
        return Err(RootSize);
    }
    files.push((target.into(), entry));
    if files.iter().map(|(_, s)| s.len()).sum::<usize>() > TOTAL_LIMIT {
        return Err(Budget);
    }
    Ok(files)
}
