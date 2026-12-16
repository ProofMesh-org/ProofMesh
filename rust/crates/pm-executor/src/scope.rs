//! Resolve the restricted, line-oriented section layout emitted by the merger.
//! Unknown forms stop before compilation instead of guessing an audit target.
use crate::probe::valid_declaration;

#[derive(Clone, Copy)]
struct Frame<'a> {
    name: &'a str,
    namespace: bool,
}

pub(crate) fn resolve<'a>(visible: &'a str, targets: &[&'a str]) -> Option<Vec<String>> {
    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut resolved = vec![None; targets.len()];
    for line in visible.lines() {
        let line = line.trim();
        let mut fields = line.split_whitespace();
        let Some(first) = fields.next() else {
            continue;
        };
        let tokens = line
            .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '\'' | '.'))
            .filter(|s| !s.is_empty());
        for word in tokens {
            match word {
                "namespace" | "section" | "end" if first != word => return None,
                "open" if stack.is_empty() => return None,
                "mutual" | "export" | "protected" => return None,
                "private"
                    if !line.starts_with("private abbrev proofMeshRootFrozenContract")
                        && !line.starts_with("private abbrev proofMeshFrozenType") =>
                {
                    return None
                }
                w if w.starts_with("proofMeshExecutorExpectedType") => return None,
                "instance"
                    if stack.iter().all(|f| f.namespace)
                        || ![
                            "local instance ",
                            "local noncomputable instance ",
                            "noncomputable local instance ",
                        ]
                        .iter()
                        .any(|prefix| line.starts_with(prefix)) =>
                {
                    return None
                }
                _ => {}
            }
        }
        match first {
            "namespace" | "section" => {
                let name = fields.next().unwrap_or("");
                let namespace = first == "namespace";
                if stack.len() >= 128
                    || fields.next().is_some()
                    || (name.is_empty() && namespace)
                    || (!name.is_empty() && !valid_declaration(name))
                {
                    return None;
                }
                stack.push(Frame { name, namespace });
            }
            "end" => {
                let frame = stack.pop()?;
                if fields.next().is_some_and(|name| name != frame.name) || fields.next().is_some() {
                    return None;
                }
            }
            "theorem" => {
                let name = fields.next()?;
                for (idx, &target) in targets.iter().enumerate().filter(|(_, t)| **t == name) {
                    let mut namespaces = stack.iter().filter(|f| f.namespace);
                    let qualified = match namespaces.next() {
                        None => target.to_string(),
                        Some(frame)
                            if namespaces.next().is_none()
                                && name == "goal"
                                && frame.name.strip_prefix("ProofMesh.Node_").is_some_and(
                                    |s| {
                                        !s.is_empty()
                                            && s.bytes()
                                                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
                                    },
                                ) =>
                        {
                            format!("{}.{name}", frame.name)
                        }
                        _ => return None,
                    };
                    if resolved[idx].replace(qualified).is_some() {
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        return None;
    }
    resolved.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_guess_unbalanced_or_ambiguous_targets() {
        for invalid in [
            "namespace A\ndef False : Prop := True\nend A\nopen A\ntheorem goal : False := by trivial",
            "private abbrev False : Prop := True\ntheorem goal : False := by trivial",
            "section\nprivate abbrev False : Prop := True\ntheorem goal : False := by trivial\nend",
            "def proofMeshExecutorExpectedType_0 : Prop := True\ntheorem goal : True := by trivial",
            "end\ntheorem goal : True := by trivial",
            "section\ntheorem goal : True := by trivial",
            "namespace Other\ntheorem goal : True := by trivial\nend Other",
            "namespace ProofMesh.Node_A\ntheorem goal : True := by trivial\nend B",
            "theorem goal : True := by trivial\ninstance : Inhabited Unit := ⟨()⟩",
            "local instance : Inhabited Unit := ⟨()⟩\ntheorem goal : True := by trivial",
            "theorem goal : True := by trivial\nexport Nat (succ)",
            "theorem goal : True := by trivial\ntheorem goal : True := by trivial",
        ] {
            assert!(resolve(invalid, &["goal"]).is_none(), "{invalid}");
        }
        for modifier in ["local", "local noncomputable", "noncomputable local"] {
            let text=format!("section S\n{modifier} instance : Inhabited Unit := ⟨()⟩\ntheorem goal : True := by trivial\nend S");
            assert_eq!(resolve(&text, &["goal"]).unwrap(), ["goal"]);
        }
    }
}
