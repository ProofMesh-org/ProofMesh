//! Deterministic recheck suggestions after a pinned toolkit entry changes.
//!
//! This module is pure domain logic. A later service can persist the
//! `ReactivationStore` entries under their stable `suggestion_id` or call
//! `reactivation_suggestion` while projecting a versioned toolkit change.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const REUSE_SCHEMA: &str = "pm.research_reuse.v1";

/// A historical route's pinned use of one toolkit entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResearchRouteToolUse {
    pub project_id: String,
    pub task_id: String,
    pub target_version: i64,
    pub route_id: String,
    pub entry_id: String,
    pub module: String,
    pub revision: String,
    /// Free-form scope keys, for example `all_finite` or `fixed_shift`.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Exact declarations used by the route. If a change names its affected
    /// declarations, at least one of these must intersect that set.
    #[serde(default)]
    pub declarations: Vec<String>,
    /// Stable pointer to the route evidence, receipt or discussion.
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolkitChangeKind {
    Updated,
    Retracted,
}

/// Versioned input from the toolkit index or retrieval layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolkitChangeEvent {
    pub event_id: String,
    pub entry_id: String,
    pub module: String,
    pub change: ToolkitChangeKind,
    /// The revision whose dependents must be reconsidered.
    pub from_revision: String,
    /// New revision for an update; a retraction has no replacement revision.
    pub to_revision: Option<String>,
    /// Only routes with at least one matching scope key are selected.
    pub affected_scopes: Vec<String>,
    /// If empty, the entry changed outside a declaration-level cut and the
    /// match is module-wide. Otherwise a route must use at least one listed
    /// declaration.
    #[serde(default)]
    pub changed_declarations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffectedResearchRoute {
    pub project_id: String,
    pub task_id: String,
    pub target_version: i64,
    pub route_id: String,
    pub pinned_revision: String,
    pub matched_scopes: Vec<String>,
    pub matched_declarations: Vec<String>,
    pub evidence_ref: String,
}

/// One suggestion for one change event, with all affected routes attached.
///
/// Its id is derived only from the event id so repeated deliveries of the same
/// event stay idempotent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactivationSuggestion {
    pub schema_version: u32,
    pub suggestion_id: String,
    pub event_id: String,
    pub entry_id: String,
    pub module: String,
    pub change: ToolkitChangeKind,
    pub from_revision: String,
    pub to_revision: Option<String>,
    pub reason: String,
    pub requires_revalidation: bool,
    pub affected_routes: Vec<AffectedResearchRoute>,
}

/// In-memory dedupe view for the stable suggestion id. A later service can
/// use the same id as a unique key instead of storing this struct verbatim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactivationStore {
    #[serde(default)]
    suggestions: BTreeMap<String, ReactivationSuggestion>,
}

fn nonempty(value: &str) -> bool {
    !value.trim().is_empty()
}

fn valid_event(event: &ToolkitChangeEvent) -> bool {
    if !nonempty(&event.event_id)
        || !nonempty(&event.entry_id)
        || !nonempty(&event.module)
        || !nonempty(&event.from_revision)
    {
        return false;
    }
    match event.change {
        ToolkitChangeKind::Updated => event
            .to_revision
            .as_deref()
            .is_some_and(|next| nonempty(next) && next != event.from_revision.as_str()),
        ToolkitChangeKind::Retracted => event.to_revision.is_none(),
    }
}

fn valid_route(route: &ResearchRouteToolUse) -> bool {
    nonempty(&route.project_id)
        && nonempty(&route.task_id)
        && nonempty(&route.route_id)
        && nonempty(&route.entry_id)
        && nonempty(&route.module)
        && nonempty(&route.revision)
        && nonempty(&route.evidence_ref)
}

fn sorted_unique<'a>(items: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    items
        .into_iter()
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn matched_scopes(route: &ResearchRouteToolUse, event: &ToolkitChangeEvent) -> Vec<String> {
    let affected = event
        .affected_scopes
        .iter()
        .map(|scope| scope.trim())
        .filter(|scope| !scope.is_empty())
        .collect::<BTreeSet<&str>>();
    sorted_unique(
        route
            .scopes
            .iter()
            .map(String::as_str)
            .filter(|scope| affected.contains(scope.trim())),
    )
}

fn matched_declarations(
    route: &ResearchRouteToolUse,
    event: &ToolkitChangeEvent,
) -> Option<Vec<String>> {
    let changed = event
        .changed_declarations
        .iter()
        .map(|declaration| declaration.trim())
        .filter(|declaration| !declaration.is_empty())
        .collect::<BTreeSet<&str>>();
    if changed.is_empty() {
        return Some(Vec::new());
    }
    let matched = sorted_unique(
        route
            .declarations
            .iter()
            .map(String::as_str)
            .filter(|declaration| changed.contains(declaration.trim())),
    );
    (!matched.is_empty()).then_some(matched)
}

fn suggestion_id(event_id: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(REUSE_SCHEMA.as_bytes());
    digest.update([0]);
    digest.update(event_id.as_bytes());
    format!("{:x}", digest.finalize())
}

#[derive(Debug, PartialEq, Eq)]
struct E4KitEntry {
    fingerprint: String,
    entry_id: String,
    module: String,
    scopes: BTreeSet<String>,
    symbols: BTreeSet<String>,
    preconditions: Option<Value>,
}

fn e4_verify_snapshot_hash(snapshot: &Value) -> Result<(), String> {
    let Some(obj) = snapshot.as_object() else {
        return Err("E4 snapshot must be a JSON object".to_string());
    };
    let Some(claimed) = obj.get("index_sha256") else {
        return Ok(());
    };
    let claimed_str = claimed
        .as_str()
        .ok_or_else(|| "E4 snapshot index_sha256 must be a string".to_string())?;
    let mut without = obj.clone();
    without.remove("index_sha256");
    let expected = format!(
        "{:x}",
        Sha256::digest(Value::Object(without).to_string().as_bytes())
    );
    if claimed_str != expected {
        return Err("E4 snapshot index_sha256 mismatch".to_string());
    }
    Ok(())
}

fn e4_source_is_complete(source: &Value) -> bool {
    if source.get("state").and_then(Value::as_str) != Some("complete") {
        return false;
    }
    if source.get("sample").and_then(Value::as_bool) != Some(false) {
        return false;
    }
    if source.get("subset").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let Some(entries) = source.get("entries").and_then(Value::as_object) else {
        return false;
    };
    if let Some(orig) = source.get("original_entry_count").and_then(Value::as_u64) {
        if orig > entries.len() as u64 {
            return false;
        }
    }
    true
}

fn e4_source<'a>(snapshot: &'a Value, source: &str) -> Result<Option<&'a Value>, String> {
    let sources = snapshot
        .get("sources")
        .and_then(Value::as_object)
        .ok_or_else(|| "E4 snapshot is missing its sources object".to_string())?;
    Ok(sources.get(source))
}

fn e4_entry_keys(source: &Value) -> Result<BTreeSet<String>, String> {
    let entries = source
        .get("entries")
        .and_then(Value::as_object)
        .ok_or_else(|| "E4 source is missing its entries object".to_string())?;
    Ok(entries.keys().cloned().collect())
}

fn e4_string_set(value: Option<&Value>) -> BTreeSet<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn e4_kit_entry(snapshot: &Value, source: &Value, key: &str) -> Result<Option<E4KitEntry>, String> {
    let entries = source
        .get("entries")
        .and_then(Value::as_object)
        .ok_or_else(|| "E4 source is missing its entries object".to_string())?;
    let Some(row) = entries.get(key) else {
        return Ok(None);
    };
    let fingerprint = row
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|value| nonempty(value))
        .ok_or_else(|| format!("E4 entry {key} is missing its fingerprint"))?;
    let contents = snapshot
        .get("contents")
        .and_then(Value::as_object)
        .ok_or_else(|| "E4 snapshot is missing its contents object".to_string())?;
    let mut body = contents
        .get(fingerprint)
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| format!("E4 content is missing for fingerprint {fingerprint}"))?;
    if let Some(provenance) = row.get("provenance").and_then(Value::as_object) {
        for (name, value) in provenance {
            body.insert(name.clone(), value.clone());
        }
    }
    if body.get("kind").and_then(Value::as_str) != Some("kit") {
        return Ok(None);
    }
    let Some(module) = body
        .get("import")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let entry_id = ["id", "qualified_name", "decl_name"]
        .iter()
        .find_map(|field| {
            body.get(*field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or(key)
        .to_owned();
    Ok(Some(E4KitEntry {
        fingerprint: fingerprint.to_owned(),
        entry_id,
        module: module.to_owned(),
        scopes: e4_string_set(body.get("applicable_shift_regimes")),
        symbols: e4_string_set(body.get("symbols")),
        preconditions: body.get("preconditions").cloned(),
    }))
}

fn e4_event_id(
    source: &str,
    from_revision: &str,
    to_revision: Option<&str>,
    entry: &E4KitEntry,
    new_fingerprint: Option<&str>,
    change: &str,
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"pm.research_reuse.e4.v1\0");
    for part in [
        source,
        from_revision,
        to_revision.unwrap_or(""),
        entry.entry_id.as_str(),
        entry.fingerprint.as_str(),
        new_fingerprint.unwrap_or(""),
        change,
    ] {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    format!("e4:{:x}", digest.finalize())
}

/// Project E4's before/after in-memory index snapshots into E3 change events.
///
/// E4 currently keeps a source-level revision and entry fingerprints rather
/// than an event log. The adapter compares the two snapshots, keeps only
/// `kind=kit` rows, and emits one deterministic event per changed entry:
/// an update for a changed fingerprint or a retraction when an old entry
/// disappears. Newly added entries have no old route to notify.
pub fn toolkit_changes_from_e4_snapshots(
    previous: &Value,
    next: &Value,
    source_name: &str,
) -> Result<Vec<ToolkitChangeEvent>, String> {
    toolkit_changes_from_e4_snapshot_history(&[previous], next, source_name)
}

/// Project the latest transition, also covering routes pinned to earlier
/// source revisions that contain the same entry. Supply the retained snapshots
/// oldest first, ending immediately before `next`. A changed, missing, or
/// non-complete (`sample`/`unavailable`) entry ends the contiguous history for
/// that entry so degraded snapshots are never mistaken for retractions.
pub fn toolkit_changes_from_e4_snapshot_history(
    history: &[&Value],
    next: &Value,
    source_name: &str,
) -> Result<Vec<ToolkitChangeEvent>, String> {
    if !nonempty(source_name) {
        return Err("source name is required".into());
    }
    let Some((&previous, earlier)) = history.split_last() else {
        return Ok(Vec::new());
    };
    e4_verify_snapshot_hash(previous)?;
    e4_verify_snapshot_hash(next)?;
    let Some(previous_source) = e4_source(previous, source_name)? else {
        return Ok(Vec::new());
    };
    let next_source = e4_source(next, source_name)?
        .ok_or_else(|| format!("E4 next snapshot has no source {source_name:?}"))?;
    if !e4_source_is_complete(previous_source) {
        return Err(format!(
            "E4 previous source {source_name:?} is not complete (sample/unavailable/shrunk); refusing to project changes"
        ));
    }
    if !e4_source_is_complete(next_source) {
        return Err(format!(
            "E4 next source {source_name:?} is not complete (sample/unavailable/shrunk); refusing to project changes"
        ));
    }
    let from_revision = previous_source
        .get("revision")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "E4 previous source revision is missing".to_string())?;
    let to_revision = next_source
        .get("revision")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "E4 next source revision is missing".to_string())?;
    let keys = e4_entry_keys(previous_source)?
        .union(&e4_entry_keys(next_source)?)
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut events = Vec::new();
    for key in keys {
        let previous_entry = e4_kit_entry(previous, previous_source, &key)?;
        let next_entry = e4_kit_entry(next, next_source, &key)?;
        let (old, new_fingerprint, event) = match (previous_entry, next_entry) {
            (Some(old), None) => {
                if from_revision == to_revision {
                    return Err(format!(
                        "E4 toolkit entry {key} retracted without advancing its source revision"
                    ));
                }
                let event_id =
                    e4_event_id(source_name, from_revision, None, &old, None, "retracted");
                let event = ToolkitChangeEvent {
                    event_id,
                    entry_id: old.entry_id.clone(),
                    module: old.module.clone(),
                    change: ToolkitChangeKind::Retracted,
                    from_revision: from_revision.to_owned(),
                    to_revision: None,
                    affected_scopes: old.scopes.iter().cloned().collect(),
                    // Module-wide: a retracted kit affects every pinned route,
                    // including routes with an empty declarations list.
                    changed_declarations: Vec::new(),
                };
                (old, None, event)
            }
            (Some(old), Some(new)) if old.fingerprint != new.fingerprint => {
                if from_revision == to_revision {
                    return Err(format!(
                        "E4 toolkit entry {key} changed without advancing its source revision"
                    ));
                }
                let event_id = e4_event_id(
                    source_name,
                    from_revision,
                    Some(to_revision),
                    &old,
                    Some(&new.fingerprint),
                    "updated",
                );
                // A changed module contract affects retained symbols too.
                let module_wide = old.module != new.module
                    || old.preconditions != new.preconditions
                    || old.scopes != new.scopes;
                let mut scopes = old.scopes.clone();
                scopes.extend(new.scopes.iter().cloned());
                let event = ToolkitChangeEvent {
                    event_id,
                    entry_id: old.entry_id.clone(),
                    module: old.module.clone(),
                    change: ToolkitChangeKind::Updated,
                    from_revision: from_revision.to_owned(),
                    to_revision: Some(to_revision.to_owned()),
                    affected_scopes: scopes.into_iter().collect(),
                    changed_declarations: if module_wide {
                        Vec::new()
                    } else {
                        old.symbols
                            .symmetric_difference(&new.symbols)
                            .cloned()
                            .collect()
                    },
                };
                (old, Some(new.fingerprint), event)
            }
            _ => continue,
        };
        let mut seen = BTreeSet::from([from_revision]);
        let start = events.len();
        for &snapshot in earlier.iter().rev() {
            e4_verify_snapshot_hash(snapshot)?;
            let Some(source) = e4_source(snapshot, source_name)? else {
                break;
            };
            if !e4_source_is_complete(source) {
                break;
            }
            if e4_kit_entry(snapshot, source, &key)?.as_ref() != Some(&old) {
                break;
            }
            let revision = source
                .get("revision")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "E4 historical source revision is missing".to_string())?;
            if revision == to_revision {
                return Err("E4 history contains the transition destination revision".into());
            }
            if seen.insert(revision) {
                let mut earlier_event = event.clone();
                earlier_event.event_id = e4_event_id(
                    source_name,
                    revision,
                    event.to_revision.as_deref(),
                    &old,
                    new_fingerprint.as_deref(),
                    if new_fingerprint.is_some() {
                        "updated"
                    } else {
                        "retracted"
                    },
                );
                earlier_event.from_revision = revision.to_owned();
                events.push(earlier_event);
            }
        }
        events[start..].reverse();
        events.push(event);
    }
    Ok(events)
}

/// Produce at most one suggestion for this event.
///
/// Selection requires the same entry and module, the revision named by the
/// change, a matching scope key and (when the change lists them) a matching
/// declaration. A retraction has the same matching rules and no next revision.
pub fn reactivation_suggestion(
    event: &ToolkitChangeEvent,
    routes: &[ResearchRouteToolUse],
) -> Option<ReactivationSuggestion> {
    if !valid_event(event) {
        return None;
    }
    let mut affected_by_route: BTreeMap<
        (String, String, i64, String, String),
        AffectedResearchRoute,
    > = BTreeMap::new();
    let ev_entry = event.entry_id.trim();
    let ev_module = event.module.trim();
    let ev_from = event.from_revision.trim();
    for route in routes {
        if !valid_route(route)
            || route.entry_id.trim() != ev_entry
            || route.module.trim() != ev_module
            || route.revision.trim() != ev_from
        {
            continue;
        }
        let scopes = matched_scopes(route, event);
        if scopes.is_empty() {
            continue;
        }
        let Some(declarations) = matched_declarations(route, event) else {
            continue;
        };
        let pinned = route.revision.trim().to_owned();
        affected_by_route
            .entry((
                route.project_id.trim().to_owned(),
                route.task_id.trim().to_owned(),
                route.target_version,
                route.route_id.trim().to_owned(),
                pinned.clone(),
            ))
            .or_insert_with(|| AffectedResearchRoute {
                project_id: route.project_id.trim().to_owned(),
                task_id: route.task_id.trim().to_owned(),
                target_version: route.target_version,
                route_id: route.route_id.trim().to_owned(),
                pinned_revision: pinned,
                matched_scopes: scopes,
                matched_declarations: declarations,
                evidence_ref: route.evidence_ref.clone(),
            });
    }
    if affected_by_route.is_empty() {
        return None;
    }
    let (reason, requires_revalidation) = match event.change {
        ToolkitChangeKind::Updated => ("toolkit_updated", true),
        ToolkitChangeKind::Retracted => ("toolkit_retracted", true),
    };
    Some(ReactivationSuggestion {
        schema_version: 1,
        suggestion_id: suggestion_id(&event.event_id),
        event_id: event.event_id.clone(),
        entry_id: event.entry_id.clone(),
        module: event.module.clone(),
        change: event.change,
        from_revision: event.from_revision.clone(),
        to_revision: event.to_revision.clone(),
        reason: reason.to_string(),
        requires_revalidation,
        affected_routes: affected_by_route.into_values().collect(),
    })
}

impl ReactivationStore {
    /// Insert a suggestion or merge newly discovered affected routes for the
    /// same `suggestion_id` when event metadata matches (e.g. sharded route
    /// scans). Returns true when a new suggestion or route was added; ignores
    /// conflicting metadata without mutating.
    pub fn accept(&mut self, suggestion: ReactivationSuggestion) -> bool {
        let id = suggestion.suggestion_id.clone();
        let Some(existing) = self.suggestions.get_mut(&id) else {
            self.suggestions.insert(id, suggestion);
            return true;
        };
        if existing.event_id != suggestion.event_id
            || existing.entry_id != suggestion.entry_id
            || existing.module != suggestion.module
            || existing.change != suggestion.change
            || existing.from_revision != suggestion.from_revision
            || existing.to_revision != suggestion.to_revision
        {
            return false;
        }
        let mut by_key: BTreeMap<(String, String, i64, String, String), AffectedResearchRoute> =
            existing
                .affected_routes
                .iter()
                .cloned()
                .map(|r| {
                    (
                        (
                            r.project_id.clone(),
                            r.task_id.clone(),
                            r.target_version,
                            r.route_id.clone(),
                            r.pinned_revision.clone(),
                        ),
                        r,
                    )
                })
                .collect();
        let before = by_key.len();
        for route in suggestion.affected_routes {
            by_key
                .entry((
                    route.project_id.clone(),
                    route.task_id.clone(),
                    route.target_version,
                    route.route_id.clone(),
                    route.pinned_revision.clone(),
                ))
                .or_insert(route);
        }
        if by_key.len() == before {
            return false;
        }
        existing.affected_routes = by_key.into_values().collect();
        true
    }

    /// Evaluate one delivery and insert its suggestion if it is new.
    /// A repeated delivery of the same event returns false.
    pub fn accept_event(
        &mut self,
        event: &ToolkitChangeEvent,
        routes: &[ResearchRouteToolUse],
    ) -> bool {
        match reactivation_suggestion(event, routes) {
            Some(suggestion) => self.accept(suggestion),
            None => false,
        }
    }

    pub fn get(&self, suggestion_id: &str) -> Option<&ReactivationSuggestion> {
        self.suggestions.get(suggestion_id)
    }

    pub fn suggestions(&self) -> impl Iterator<Item = &ReactivationSuggestion> {
        self.suggestions.values()
    }

    pub fn len(&self) -> usize {
        self.suggestions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.suggestions.is_empty()
    }
}
