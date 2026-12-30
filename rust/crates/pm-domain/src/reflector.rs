//! Deterministic decomposition policy. No model calls, proof claims or tree edits.

mod residual;
mod syntax;

use residual::residual_goal_error;
use std::collections::{HashMap, HashSet};
use syntax::{shape, tokens};

/// Count nodes in a consecutive run, including its first goal.
pub const MAX_SAME_SHAPE: usize = 3;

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
    let child_tokens: Vec<_> = children
        .iter()
        .map(|&id| get(id).map(|statement| (id, tokens(statement))))
        .collect::<Result<_, _>>()?;
    if let Some(error) = residual_goal_error(&tokens(root), &child_tokens) {
        return Err(error);
    }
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
mod tests;
