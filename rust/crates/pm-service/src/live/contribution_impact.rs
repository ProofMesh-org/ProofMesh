use pm_domain::{canonical_member, ContributionNode, DomainError};
use regex_automata::meta::Regex;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

// Match the Python guard's visible_source, including fallback to the original
// statement when a block comment is unbalanced. Whitespace separates tokens.
fn visible_source(statement: &str) -> Cow<'_, str> {
    if !statement.contains("/-") && !statement.contains("--") && !statement.contains("-/") {
        return Cow::Borrowed(statement);
    }
    let mut source = String::new();
    let mut rest = statement;
    let mut depth = 0usize;
    while !rest.is_empty() {
        if depth == 0 && rest.starts_with("/-") {
            depth = 1;
            source.push(' ');
            let after = &rest[2..];
            let Some(third) = after.chars().next() else {
                return Cow::Borrowed(statement);
            };
            rest = &after[third.len_utf8()..];
        } else if depth > 0 && rest.starts_with("/-") {
            depth += 1;
            rest = &rest[2..];
        } else if rest.starts_with("-/") {
            if depth == 0 {
                return Cow::Borrowed(statement);
            }
            depth -= 1;
            rest = &rest[2..];
        } else if depth == 0 && rest.starts_with("--") {
            source.push(' ');
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
        } else {
            let ch = rest.chars().next().expect("nonempty source");
            if depth == 0 {
                source.push(ch);
            }
            rest = &rest[ch.len_utf8()..];
        }
    }
    if depth == 0 {
        Cow::Owned(source)
    } else {
        Cow::Borrowed(statement)
    }
}

fn template(visible: &str) -> impl Iterator<Item = Option<&str>> {
    // Python's Unicode \w accepts letters, numeric characters and underscore.
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\pL\pN_]+|[^\s\x1c-\x1f\pL\pN_]").unwrap());
    static DECIMAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{Nd}+$").unwrap());
    TOKEN.find_iter(visible).map(move |m| {
        let token = &visible[m.range()];
        (!DECIMAL.is_match(token)).then_some(token)
    })
}

fn repeated_template(siblings: &[&ContributionNode]) -> bool {
    if siblings.len() < 2 {
        return false;
    }
    let visible = visible_source(&siblings[0].statement);
    let first: Vec<_> = template(&visible).collect();
    siblings[1..]
        .iter()
        .all(|child| template(&visible_source(&child.statement)).eq(first.iter().copied()))
}

pub(super) fn proof_impact<'a>(
    nodes: &'a [ContributionNode],
    by_id: &BTreeMap<&str, &'a ContributionNode>,
) -> Result<BTreeMap<&'a str, f64>, DomainError> {
    let mut children = BTreeMap::new();
    for child in nodes.iter().filter(|n| n.status != "PRUNED") {
        let Some(parent) = child.parent_node_id.as_deref().and_then(|id| by_id.get(id)) else {
            continue;
        };
        if parent.status == "DECOMPOSED"
            && parent.contributor.as_deref().is_some_and(|c| !c.is_empty())
        {
            children
                .entry(parent.node_id.as_str())
                .or_insert_with(Vec::new)
                .push(child);
        }
    }
    // Only ancestors of credited leaves can affect the result. Compare each
    // such sibling group once, even when multiple leaves share the path.
    let mut repeated = BTreeMap::new();
    let mut impact: BTreeMap<&str, f64> = BTreeMap::new();
    for leaf in nodes.iter().filter(|n| n.status == "VERIFIED") {
        let Some(solver) = leaf
            .contributor
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(canonical_member)
        else {
            continue;
        };
        let points = match leaf.difficulty.as_str() {
            "chore" => 2.,
            "normal" => 6.,
            "hard" => 14.,
            _ => {
                return Err(DomainError::Internal(
                    "invalid verified node difficulty".into(),
                ))
            }
        };
        *impact.entry(solver).or_default() += points;
        let mut seen = BTreeSet::new();
        let mut parent_id = leaf.parent_node_id.as_deref();
        let mut share = points * 0.2;
        while let Some(parent) = parent_id
            .and_then(|id| by_id.get(id))
            .filter(|n| n.status != "PRUNED")
        {
            if !seen.insert(parent.node_id.as_str()) {
                break;
            }
            if parent.status == "DECOMPOSED"
                && !*repeated.entry(parent.node_id.as_str()).or_insert_with(|| {
                    children
                        .get(parent.node_id.as_str())
                        .is_some_and(|siblings| repeated_template(siblings))
                })
            {
                if let Some(author) = parent
                    .contributor
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .map(canonical_member)
                {
                    *impact.entry(author).or_default() +=
                        share * if author == solver { 0.25 } else { 1. };
                }
            }
            parent_id = parent.parent_node_id.as_deref();
            share *= 0.5;
        }
    }
    Ok(impact)
}

#[cfg(test)]
mod tests {
    use super::{template, visible_source};

    #[test]
    fn templates_ignore_decimal_values_and_comments_but_keep_token_boundaries() {
        let same = |a: &str, b: &str| {
            let a = visible_source(a);
            let b = visible_source(b);
            let equal = template(&a).eq(template(&b));
            equal
        };
        assert!(same("∀ x, x = 42", "∀ /- note -/ x, x = ٣ -- comment"));
        assert!(!same("a1 = 1", "a2 = 1"));
        assert!(!same("x = 2", "x = 3 + 1"));
        assert!(!same("x = 3 + 1", "x = 2"));
    }

    #[test]
    fn visible_source_follows_basic_lean_third_char_rule() {
        let hidden = "/-/- -/\nTrue\n-- -/";
        assert!(visible_source(hidden).contains("True"));
        assert_eq!(visible_source("/-"), "/-");
        assert_eq!(visible_source("/-/"), "/-/");
        assert_eq!(visible_source("/--/"), "/--/");
        assert!(visible_source("/- /--/ -/").trim().is_empty());
        assert!(visible_source("/--/- -/ -/").trim().is_empty());
    }
}
