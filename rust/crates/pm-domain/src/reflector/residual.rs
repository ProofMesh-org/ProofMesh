/// Split a proposition on implication arrows at the current expression level.
///
/// Lean's implication is right associative, so `Q → R → P` becomes the two
/// premises `Q`, `R` and the conclusion `P`. Arrows inside a parenthesized
/// premise remain part of that premise. This deliberately stays syntactic and
/// does not attempt logical equivalence.
fn strip_redundant_parentheses(mut tokens: Vec<&str>) -> Vec<&str> {
    loop {
        if tokens.len() < 2 || tokens[0] != "(" || tokens[tokens.len() - 1] != ")" {
            return tokens;
        }
        let mut depth = 0usize;
        let mut wraps = true;
        for (index, token) in tokens.iter().enumerate() {
            match *token {
                "(" => depth += 1,
                ")" => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 && index + 1 < tokens.len() {
                wraps = false;
                break;
            }
        }
        if !wraps {
            return tokens;
        }
        tokens = tokens[1..tokens.len() - 1].to_vec();
    }
}

fn top_level_implication<'b>(tokens: &[&'b str]) -> Option<(Vec<Vec<&'b str>>, Vec<&'b str>)> {
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut premises = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match *token {
            "(" | "{" | "[" => depth += 1,
            ")" | "}" | "]" => depth = depth.saturating_sub(1),
            "→" if depth == 0 => {
                if index == start {
                    return None;
                }
                premises.push(tokens[start..index].to_vec());
                start = index + 1;
            }
            _ => {}
        }
    }
    if premises.is_empty() || start == tokens.len() {
        return None;
    }
    Some((
        premises
            .into_iter()
            .map(strip_redundant_parentheses)
            .collect(),
        strip_redundant_parentheses(tokens[start..].to_vec()),
    ))
}

fn implication_chain<'b>(tokens: &[&'b str]) -> Option<(Vec<Vec<&'b str>>, Vec<&'b str>)> {
    let mut current = tokens.to_vec();
    let mut premises = Vec::new();
    loop {
        let Some((nested, conclusion)) = top_level_implication(&current) else {
            return (!premises.is_empty()).then_some((premises, current));
        };
        premises.extend(nested);
        current = conclusion;
    }
}

/// Reject the tautological residual split `P -> Q, Q → P`.
///
/// A `Q → P` child does not reduce the parent obligation when the same
/// decomposition also supplies Q. Both newly-created and shared children are
/// passed through `children`, so the check runs before the transaction writes
/// any new nodes or edges. A conditional case split such as `Q → P` and
/// `¬Q → P` remains valid because neither branch supplies its own premise.
pub(super) fn residual_goal_error(
    parent: &[&str],
    children: &[(&str, Vec<&str>)],
) -> Option<String> {
    for (residual_id, residual) in children {
        let Some((premises, conclusion)) = implication_chain(residual) else {
            continue;
        };
        if conclusion != parent {
            continue;
        }
        let mut premise_ids = Vec::with_capacity(premises.len());
        for premise in &premises {
            let Some((id, _)) = children.iter().find(|(_, statement)| statement == premise) else {
                premise_ids.clear();
                break;
            };
            premise_ids.push(*id);
        }
        if !premise_ids.is_empty() && premise_ids.len() == premises.len() {
            let rendered = premises
                .iter()
                .map(|tokens| tokens.join(" "))
                .collect::<Vec<_>>()
                .join("; ");
            return Some(format!(
                "REFLECTOR_RESIDUAL_GOAL: child {residual_id:?} concludes the parent after adding premise(s) [{rendered}] supplied by child ID(s) {premise_ids:?}; submit the independent lemma separately or revise the split"
            ));
        }
    }
    None
}
