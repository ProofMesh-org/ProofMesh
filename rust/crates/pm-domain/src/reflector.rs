//! Deterministic decomposition policy. No model calls, proof claims or tree edits.
use std::collections::{HashMap, HashSet};

/// Count nodes in a consecutive run, including its first goal.
pub const MAX_SAME_SHAPE: usize = 3;

// Keep token boundaries (f x is not fx), string literals and quoted names.
// Only erase a declaration's name, comments and redundant outer grouping.
fn tokens(mut s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    while let Some(c) = s.chars().next() {
        if c.is_whitespace() {
            s = s.trim_start();
            continue;
        }
        if s.starts_with("--") {
            s = s.split_once('\n').map_or("", |(_, tail)| tail);
            continue;
        }
        if let Some(rest) = s.strip_prefix("/-") {
            s = rest;
            let mut depth = 1;
            while depth > 0 && !s.is_empty() {
                if let Some(rest) = s.strip_prefix("/-") {
                    depth += 1;
                    s = rest;
                } else if let Some(rest) = s.strip_prefix("-/") {
                    depth -= 1;
                    s = rest;
                } else {
                    s = &s[s.chars().next().unwrap().len_utf8()..];
                }
            }
            continue;
        }
        let word = |x: char| x.is_alphanumeric() || matches!(x, '_' | '\'' | '?' | '!');
        let mut len = c.len_utf8();
        if c == '"' || c == '«' {
            let mut escaped = false;
            for x in s[len..].chars() {
                len += x.len_utf8();
                if !escaped && ((c == '"' && x == '"') || (c == '«' && x == '»')) {
                    break;
                }
                escaped = !escaped && x == '\\';
            }
        } else if word(c) {
            len = s.find(|x| !word(x)).unwrap_or(s.len());
        }
        out.push(&s[..len]);
        s = &s[len..];
    }
    let mut t = out.as_slice();
    if matches!(t.first(), Some(&"theorem" | &"lemma" | &"example")) {
        t = &t[1..];
        if out[0] != "example" && !t.is_empty() {
            t = &t[1..];
            while t.len() >= 2 && t[0] == "." {
                t = &t[2..];
            }
        }
        if t.first() == Some(&":") {
            t = &t[1..];
        }
    }
    // Count enclosing pairs in one pass, including heavily nested inputs.
    let left = t.iter().take_while(|&&x| x == "(").count();
    let right = t.iter().rev().take_while(|&&x| x == ")").count();
    let mut depth = left;
    let mut wrappers = left.min(right);
    for tok in &t[left..t.len() - right] {
        match *tok {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            _ => {}
        }
        wrappers = wrappers.min(depth);
    }
    if depth != right {
        wrappers = 0;
    }
    t[wrappers..t.len() - wrappers].to_vec()
}

pub fn check_child(parent: &str, child: &str) -> Result<(), String> {
    let goal = tokens(child);
    if matches!(
        goal.as_slice(),
        [] | ["True" | "False" | "⊤" | "⊥"] | ["_root_", ".", "True" | "False"]
    ) {
        return Err("REFLECTOR_EMPTY_GOAL: supply a substantive child proposition".into());
    }
    if goal == tokens(parent) {
        return Err(
            "REFLECTOR_PARENT_COPY: prove directly or split into a different obligation".into(),
        );
    }
    Ok(())
}

// Conservative syntactic shape: rename simple binders and single-letter variables consistently.
// Do not abstract numerals, qualified names, operators or arbitrary constants.
fn shape(s: &str) -> Vec<String> {
    let t = tokens(s);
    let binders: HashSet<_> = t
        .windows(3)
        .enumerate()
        .filter(|(i, w)| {
            // A typed term such as (0 : ℕ) or (pi : ℝ) is not a binder.
            w[2] == ":"
                && w[1].starts_with(char::is_lowercase)
                && match w[0] {
                    "∀" | "∃" => true,
                    "(" | "{" => {
                        (*i == 0 || matches!(t[*i - 1], "∀" | "∃" | ")" | "}"))
                            && matches!(t.get(*i + 4), Some(&")" | &"}"))
                            && matches!(t.get(*i + 5), Some(&":" | &"," | &"(" | &"{" | &"→"))
                    }
                    _ => false,
                }
                && w[1]
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '\'' | '?' | '!'))
        })
        .map(|(_, w)| w[1])
        .collect();
    let mut vars = HashMap::new();
    t.iter()
        .enumerate()
        .map(|(i, &x)| {
            if (binders.contains(x) || x.len() == 1 && x.as_bytes()[0].is_ascii_lowercase())
                && (i == 0 || t[i - 1] != ".")
                && t.get(i + 1) != Some(&".")
            {
                let next = vars.len();
                format!("#{}", vars.entry(x).or_insert(next))
            } else {
                x.to_owned()
            }
        })
        .collect()
}

/// Check only newly attached edges, including both sides of a shared subtree.
/// Inputs are the locked live DAG, with the proposed edges already included.
pub fn check_split<'a>(
    parent: &'a str,
    children: &[&'a str],
    statements: &HashMap<&'a str, &'a str>,
    edges: impl Iterator<Item = (&'a str, &'a str)>,
) -> Result<(), String> {
    let mut up: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut down: HashMap<&str, Vec<&str>> = HashMap::new();
    for (p, c) in edges {
        up.entry(c).or_default().push(p);
        down.entry(p).or_default().push(c);
    }
    let get = |id: &str| {
        statements
            .get(id)
            .copied()
            .ok_or_else(|| "REFLECTOR_MISSING_NODE: missing live statement".to_string())
    };
    let root = get(parent)?;
    let key = shape(root);
    let run = |start: &'a str, links: &HashMap<&'a str, Vec<&'a str>>| -> Result<usize, String> {
        let mut level = HashSet::from([start]);
        for depth in 1..MAX_SAME_SHAPE {
            let mut next = HashSet::new();
            for id in level {
                for &other in links.get(id).into_iter().flatten() {
                    if shape(get(other)?) == key {
                        next.insert(other);
                    }
                }
            }
            if next.is_empty() {
                return Ok(depth);
            }
            level = next;
        }
        Ok(MAX_SAME_SHAPE)
    };
    let mut above = None;
    for &id in children {
        let child = get(id)?;
        check_child(root, child)?;
        if shape(child) == key {
            let levels = match above {
                Some(n) => n,
                None => run(parent, &up)?,
            };
            above = Some(levels);
            if levels + run(id, &down)? > MAX_SAME_SHAPE {
                return Err(
                    "REFLECTOR_SHAPE_LIMIT: more than three consecutive same-shape goals; replan"
                        .into(),
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_copies_but_preserves_tokens() {
        let parent = "theorem Demo.parent : f x = 3";
        for child in [
            "f x=3",
            "lemma other : ((f x = 3))",
            "f /- a /- b -/ -/ x = 3 -- note",
        ] {
            assert!(check_child(parent, child)
                .unwrap_err()
                .contains("PARENT_COPY"));
        }
        for child in ["fx = 3", "f x = 4", "f X = 3", "True → f x = 3"] {
            check_child(parent, child).unwrap();
        }
        check_child("s = \"a b\"", "s = \"ab\"").unwrap();
        assert_eq!(tokens("((x)+(y))"), tokens("(x)+(y)"));
    }

    #[test]
    fn rejects_only_bare_constants() {
        for child in [
            "True",
            "((False))",
            "⊤",
            "⊥",
            "theorem stub : _root_.True",
            "/- note -/",
        ] {
            assert!(check_child("G", child).unwrap_err().contains("EMPTY_GOAL"));
        }
        check_child("G", "P → False").unwrap();
        check_child("G", "True ∧ P").unwrap();
    }

    #[test]
    fn type_ascriptions_do_not_rename_numbers_or_constants() {
        assert_ne!(shape("(0 : ℕ) < n"), shape("(1 : ℕ) < n"));
        assert_ne!(shape("(2 : ℤ) = 2"), shape("(3 : ℤ) = 3"));
        assert_ne!(shape("(pi : ℝ) < n"), shape("(tau : ℝ) < n"));
        assert_ne!(shape("(⊤ : Prop)"), shape("(⊥ : Prop)"));
        assert_eq!(
            shape("∀ (num : Nat), P num"),
            shape("∀ (next : Nat), P next")
        );
    }

    #[test]
    fn counts_consecutive_nodes_through_shared_edges() {
        let mut statements = HashMap::from([
            ("a", "P x"),
            ("b", "P y"),
            ("c", "P z"),
            ("d", "P w"),
            ("e", "Q x"),
        ]);
        let edges = [("a", "b"), ("b", "c"), ("c", "d"), ("e", "b")];
        check_split("b", &["c"], &statements, edges[..2].iter().copied()).unwrap();
        for (parent, child) in [("a", "b"), ("b", "c"), ("c", "d")] {
            assert!(
                check_split(parent, &[child], &statements, edges.into_iter())
                    .unwrap_err()
                    .contains("SHAPE_LIMIT")
            );
        }
        statements.insert("b", "Different y");
        check_split("c", &["d"], &statements, edges.into_iter()).unwrap();
        assert_eq!(shape("∀ num : Nat, P num"), shape("∀ next : Nat, P next"));
        assert_ne!(shape("P x x"), shape("P x y"));
        assert_ne!(shape("P 2"), shape("P 3"));
    }
}
