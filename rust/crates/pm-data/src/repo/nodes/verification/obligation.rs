//! Freeze the same Lean goal, prerequisites and helpers as the pre-0026 L1 runner.
use crate::DataError;
use serde_json::Value;
use sqlx::{PgConnection, Row};

pub(super) struct Obligation {
    pub task_id: String,
    pub imports: Vec<String>,
    pub source: String,
    pub signature: String,
}

fn strings(raw: &str) -> Result<Vec<String>, DataError> {
    serde_json::from_str(raw).map_err(|e| DataError::Decode(e.to_string()))
}

fn proposition(s: &str) -> String {
    if !s.contains(['\n', '\r']) && !s.contains(":=") && !s.contains("--") {
        return format!("({s})");
    }
    format!("(\n  {}\n)", s.replace('\n', "\n  "))
}

pub(super) async fn obligation(
    db: &mut PgConnection,
    node: &str,
    body: &str,
    helpers: &str,
    extra: &[String],
) -> Result<Obligation, DataError> {
    let row = sqlx::query(
        "SELECT n.statement,n.task_id,n.imports,n.depends_on,t.allowed_imports,
        t.shared_prelude,t.trusted_module_versions,t.overlay_pins,t.backend,t.status
        FROM nodes n JOIN tasks t USING(task_id) WHERE n.node_id=$1",
    )
    .bind(node)
    .fetch_one(&mut *db)
    .await?;
    if row.try_get::<&str, _>("backend")? != "lean"
        || !matches!(
            row.try_get::<&str, _>("status")?,
            "ACTIVE" | "GOLDBACH_STANDBY"
        )
    {
        return Err(DataError::Conflict(
            "native verification requires an active Lean task".into(),
        ));
    }
    let task_id: String = row.try_get("task_id")?;
    let allowed = strings(row.try_get("allowed_imports")?)?;
    let mut imports = strings(row.try_get("imports")?)?;
    let mut hypotheses = Vec::new();
    let deps = strings(row.try_get("depends_on")?)?;
    let mut inherited = Vec::new();
    // Bind each prerequisite once, in first-seen order.
    let mut seen = std::collections::BTreeSet::new();
    for id in &deps {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let (statement, modules) = sqlx::query_as::<_, (String, String)>(
            "SELECT statement,imports FROM nodes WHERE node_id=$1 AND task_id=$2 AND status<>'PRUNED'",
        )
        .bind(id)
        .bind(&task_id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| DataError::Conflict(format!("missing hypothesis {id}")))?;
        inherited.extend(strings(&modules)?);
        hypotheses.push((id.clone(), statement));
    }

    // Hypotheses must typecheck in the same environment as the target.
    // Apply the same allowlist and build pins to inherited and explicit imports.
    for module in extra.iter().chain(&inherited) {
        if !imports.contains(module) {
            if !allowed.contains(module) {
                return Err(DataError::Conflict(format!("import not allowed: {module}")));
            }
            imports.push(module.clone());
        }
    }
    imports.sort();
    imports.dedup();
    let pins: Value = serde_json::from_str(row.try_get("trusted_module_versions")?)
        .map_err(|e| DataError::Decode(e.to_string()))?;
    let overlays: Value = serde_json::from_str(row.try_get("overlay_pins")?)
        .map_err(|e| DataError::Decode(e.to_string()))?;
    let mut source = String::new();
    for module in &imports {
        if overlays.get(module).is_some()
            || pins["modules"].get(module).is_some()
            || pins.get(module).is_some()
        {
            return Err(DataError::Unavailable(
                "pinned modules require a matching verified build".into(),
            ));
        }
        source.push_str(&format!("import {module}\n"));
    }
    let prelude: &str = row.try_get("shared_prelude")?;
    if !prelude.is_empty() {
        source.push_str(&format!(
            "section\nnamespace ProofMesh.Shared\n{prelude}\nend ProofMesh.Shared\nend\n"
        ));
    }
    if !node.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(DataError::Conflict("invalid Lean node identifier".into()));
    }
    let namespace = format!("ProofMesh.Node_{node}");
    source.push_str(&format!("section\nnamespace {namespace}\n"));
    let mut signature = "theorem goal".to_owned();
    let mut frozen = String::new();
    for (id, stmt) in hypotheses {
        if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(DataError::Conflict("invalid hypothesis identifier".into()));
        }
        let term = proposition(&stmt);
        source.push_str(&format!("example : Prop := {term}\n"));
        signature.push_str(&format!(" ({id} : {term})"));
        frozen.push_str(&format!("{term} → "));
    }
    let target = proposition(row.try_get("statement")?);
    signature.push_str(&format!(" : {target}"));
    if !helpers.trim().is_empty() || !frozen.is_empty() {
        source.push_str(&format!("private abbrev proofMeshFrozenType : Prop :=\n  {frozen}{target}\nsection ProofMeshHelpers\n{helpers}\n"));
    }
    source.push_str(&format!(
        "{signature} :=\n  {}\n",
        body.replace('\n', "\n  ")
    ));
    if !helpers.trim().is_empty() || !frozen.is_empty() {
        source.push_str("end ProofMeshHelpers\nexample : proofMeshFrozenType := @goal\n");
    }
    source.push_str(&format!("end {namespace}\nend\n"));
    Ok(Obligation {
        task_id,
        imports,
        source,
        signature,
    })
}
