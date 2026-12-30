use regex::Regex;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use toml::Table;

pub(super) fn production_deps(manifest: &Table) -> BTreeSet<&str> {
    let mut deps = BTreeSet::new();
    let targets = manifest
        .get("target")
        .and_then(|v| v.as_table())
        .into_iter()
        .flat_map(|t| t.values())
        .filter_map(|v| v.as_table());
    for table in std::iter::once(manifest).chain(targets) {
        for section in ["dependencies", "build-dependencies"] {
            if let Some(entries) = table.get(section).and_then(|v| v.as_table()) {
                for (name, spec) in entries {
                    deps.insert(name.as_str());
                    if let Some(package) = spec.get("package").and_then(|v| v.as_str()) {
                        deps.insert(package);
                    }
                }
            }
        }
    }
    deps
}

pub(super) fn architecture(root: &Path, errors: &mut Vec<String>) -> Result<(), String> {
    let pattern = concat!(
        "(?i:parity|vaughan|liouville|goldbach|grh[_-]|riemann",
        "|task[_-]breaker|reflux[_-]congestion|catalogue-paused",
        "|pm[_-](?:success[_-]miner|barrier[_-]ledger))",
    );
    let topic = Regex::new(pattern).unwrap();
    let workspace_path = root.join("Cargo.toml");
    if !workspace_path.is_file() {
        return Ok(());
    }
    let workspace: Table =
        toml::from_str(&fs::read_to_string(workspace_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let members: Vec<&str> = workspace
        .get("workspace")
        .and_then(|t| t.get("members"))
        .and_then(|m| m.as_array())
        .map(|arr| arr.iter().filter_map(|m| m.as_str()).collect())
        .unwrap_or_default();
    let has_concrete_members = members.iter().any(|m| !m.contains('*'));
    let policy = root.join("architecture.toml");
    let limits: Table = if policy.is_file() {
        toml::from_str(&fs::read_to_string(&policy).map_err(|e| e.to_string())?)
            .map_err(|e| format!("{}: {e}", policy.display()))?
    } else {
        if has_concrete_members {
            let display = policy.display();
            errors.push(format!("missing architecture policy at {display}"));
        }
        Table::new()
    };
    let approved = |path: &str| {
        limits
            .get("members")
            .and_then(|t| t.get(path))
            .and_then(|n| n.as_integer())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
    };
    if !members.is_empty() {
        let enforce_members = has_concrete_members || limits.contains_key("members");
        for member in &members {
            if topic.is_match(member) || (enforce_members && approved(member) == 0) {
                errors.push(format!(
                    "unapproved workspace member {member} (architecture RFC required)"
                ));
            }
        }
    }
    let crates = root.join("crates");
    if crates.is_dir() {
        for entry in fs::read_dir(crates).map_err(|e| e.to_string())? {
            let dir = entry.map_err(|e| e.to_string())?.path();
            let manifest = dir.join("Cargo.toml");
            if !dir.join("src").is_dir() || !manifest.is_file() {
                continue;
            }
            let table: Table =
                toml::from_str(&fs::read_to_string(&manifest).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            for dep in production_deps(&table) {
                let package = table
                    .get("dependencies")
                    .and_then(|t| t.get(dep))
                    .and_then(|d| d.get("package"))
                    .and_then(|p| p.as_str())
                    .unwrap_or(dep);
                if topic.is_match(dep) || topic.is_match(package) {
                    errors.push(format!(
                        "{}: research dependency {package}",
                        manifest.display()
                    ));
                }
            }
        }
    }
    Ok(())
}
