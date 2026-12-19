//! Pure counterpart of the legacy gateway's `catalogue_items` merge.
//! Discovery precedes selection, public detail checks and any Host updates.

use crate::{goldbach_sync::ExternalState, is_goldbach_gap_id, GoldbachCatalogue};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// One desk's catalogue-status manifest, registry at that revision and confirmed
/// active rows. Supply the entire listing, never an individual pagination page.
pub struct DeskSnapshot<'a> {
    pub problem: &'a str,
    /// Object with `catalogue_revision` and `gaps`.
    pub manifest: &'a Value,
    /// This desk's registry object with its own `gaps` array.
    pub registry: &'a Value,
    pub active: &'a [Value],
    /// Upstream's total when supplied. Without it the caller must confirm completion.
    pub available: Option<usize>,
}

#[derive(Debug, PartialEq)]
pub struct CatalogueItem {
    pub problem: String,
    pub revision: String,
    pub registered: Option<Value>,
    /// False for an existing task absent from the confirmed active listing.
    /// Its ranking fields come from the previous cache.
    pub listed: bool,
    pub metadata: Value,
    pub first_seen_at: Option<f64>,
    pub points: Option<i64>,
    pub readiness: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct MergedCatalogue {
    pub items: BTreeMap<String, CatalogueItem>,
    /// Includes discoveries that have never been imported.
    pub first_seen: Map<String, Value>,
    /// Starting cache for reconciliation. Keep inactive, conflicted and unvisited
    /// Host entries intact until their frozen contracts have been checked.
    pub retained: Map<String, Value>,
}

#[derive(Debug, PartialEq, Eq, Error)]
pub enum MergeError {
    #[error("incomplete or invalid gateway desk snapshot")]
    InvalidSnapshot,
    #[error("duplicate desk or catalogue ID")]
    Duplicate,
    #[error("invalid gateway catalogue history")]
    InvalidHistory,
    #[error("invalid catalogue observation time")]
    InvalidTime,
}

fn index(rows: &[Value]) -> Result<BTreeMap<&str, &Value>, MergeError> {
    let mut entries = BTreeMap::new();
    for row in rows {
        let id = row["id"]
            .as_str()
            .filter(|id| id.len() <= 200 && is_goldbach_gap_id(id))
            .ok_or(MergeError::InvalidSnapshot)?;
        if ExternalState::parse(row).is_none() {
            return Err(MergeError::InvalidSnapshot);
        }
        if entries.insert(id, row).is_some() {
            return Err(MergeError::Duplicate);
        }
    }
    Ok(entries)
}

fn gaps(source: &Value) -> Result<BTreeMap<&str, &Value>, MergeError> {
    index(
        source["gaps"]
            .as_array()
            .ok_or(MergeError::InvalidSnapshot)?,
    )
}

impl DeskSnapshot<'_> {
    fn validate(&self) -> Result<&str, MergeError> {
        if self.problem.is_empty()
            || !self
                .problem
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || self.available.is_some_and(|n| n != self.active.len())
        {
            return Err(MergeError::InvalidSnapshot);
        }
        self.manifest["catalogue_revision"]
            .as_str()
            .filter(|s| {
                s.len() == 40
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or(MergeError::InvalidSnapshot)
    }
}

/// A compact registry can omit the statement. Only synthesize a contract
/// from the combined publication when both statement and file are present.
fn registered_gap(known: Option<&Value>, metadata: &Value) -> Option<Value> {
    let has_statement = |gap: &Value| gap["statement"].as_str().is_some_and(|s| !s.is_empty());
    let normalize_module = |mut gap: Value| -> Value {
        if !gap["module"].as_str().is_some_and(|s| !s.is_empty()) {
            if let Some(file) = gap["file"].as_str().filter(|s| !s.is_empty()) {
                let file = file.strip_prefix("lean/").unwrap_or(file);
                let module = file.strip_suffix(".lean").unwrap_or(file).replace('/', ".");
                gap["module"] = module.into();
            }
        }
        gap
    };
    if known.is_some_and(has_statement) {
        return known.cloned().map(normalize_module);
    }
    if !has_statement(metadata) {
        return known.cloned();
    }
    if metadata["file"].as_str().is_none_or(str::is_empty) {
        return known.cloned();
    }
    Some(normalize_module(metadata.clone()))
}

fn merge_publication(
    id: &str,
    row: &Value,
    summary: &Value,
    known: Option<&Value>,
) -> (Value, Option<Value>) {
    let mut fields = row.as_object().cloned().unwrap_or_default();
    if let Some(summary) = summary.as_object() {
        fields.extend(summary.clone());
    }
    let mut metadata = Value::Object(fields);
    metadata["id"] = id.into();
    let registered = registered_gap(known, &metadata);
    // A stale summary's false flag cannot reopen a task closed on the desk.
    for flag in [
        "proved",
        "resolved",
        "refutation",
        "answer_review",
        "claims_closed",
        "grace_period",
    ] {
        if row[flag] == true {
            metadata[flag] = true.into();
        }
    }
    let generated = id.contains("-cut-")
        || row["generated"] == true
        || summary["generated"] == true
        || registered
            .as_ref()
            .is_some_and(|gap| gap["generated"] == true);
    metadata["generated"] = generated.into();
    (metadata, registered)
}

fn first_seen_at(
    id: &str,
    prior: &Value,
    seen: &mut Map<String, Value>,
    listed: bool,
    now: f64,
) -> Result<Option<f64>, MergeError> {
    // Preserve the original JSON number, including integer zero, on replay.
    let stamp = if !prior["first_seen_at"].is_null() {
        prior["first_seen_at"].clone()
    } else if let Some(value) = seen.get(id).filter(|v| !v.is_null()) {
        value.clone()
    } else if listed {
        now.into()
    } else {
        return Ok(None);
    };
    let time = stamp
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .ok_or(MergeError::InvalidHistory)?;
    if listed {
        seen.insert(id.into(), stamp);
    }
    Ok(Some(time))
}

/// Merge a scoped set of desks with the Host catalogue and the previous
/// `goldbach_gateway_catalogue` document (null on first run). All inputs remain
/// untouched on error. The document's public details are independent of this merge.
pub fn merge(
    desks: &[DeskSnapshot<'_>],
    existing: &GoldbachCatalogue,
    previous: &Value,
    now: f64,
) -> Result<MergedCatalogue, MergeError> {
    if !now.is_finite() || now < 0.0 {
        return Err(MergeError::InvalidTime);
    }
    let old = &previous["catalogue"];
    let seen = &previous["first_seen"];
    if [previous, old, seen]
        .iter()
        .any(|v| !v.is_null() && !v.is_object())
    {
        return Err(MergeError::InvalidHistory);
    }
    let mut first_seen = seen.as_object().cloned().unwrap_or_default();
    let mut items = BTreeMap::new();
    let mut problems = BTreeSet::new();
    let mut claimed_ids = BTreeSet::new();
    for desk in desks {
        let problem = desk.problem;
        let revision = desk.validate()?;
        if !problems.insert(problem) {
            return Err(MergeError::Duplicate);
        }
        let known = gaps(desk.registry)?;
        let published = gaps(desk.manifest)?;
        let active = index(desk.active)?;

        // Only listed IDs can introduce new tasks. Also revisit Host tasks
        // belonging to the desk, even those removed from both publications.
        let mut ids: BTreeSet<_> = active.keys().copied().collect();
        ids.extend(existing.keys().map(String::as_str).filter(|id| {
            known.contains_key(id) || published.contains_key(id) || old[id]["problem"] == problem
        }));
        for id in ids {
            // Reserve even a quarantined ID before skipping it, so desk
            // order cannot turn an old conflict into a new discovery.
            if !claimed_ids.insert(id) {
                return Err(MergeError::Duplicate);
            }
            let prior = &old[id];
            let row = active.get(id).copied().unwrap_or(&Value::Null);
            let summary = published.get(id).copied().unwrap_or(&Value::Null);
            let listed = !row.is_null();
            let registry_gap = known.get(id).copied();
            let (metadata, registered) = if !listed && summary.is_null() && registry_gap.is_none() {
                // Only the last confirmed contract remains. Its historical
                // claims flag is not evidence for a claims-only pause.
                if prior["refresh_failed"] == true {
                    continue;
                }
                if prior["gap"]["id"] != id || id.len() > 200 || !is_goldbach_gap_id(id) {
                    return Err(MergeError::InvalidHistory);
                }
                let generated = id.contains("-cut-") || prior["generated"] != false;
                let metadata =
                    serde_json::json!({"id":id,"generated":generated,"claims_closed":false});
                (metadata, Some(prior["gap"].clone()))
            } else {
                merge_publication(id, row, summary, registry_gap)
            };

            let ranking = if listed { row } else { prior };
            items.insert(
                id.into(),
                CatalogueItem {
                    problem: problem.into(),
                    revision: revision.into(),
                    registered,
                    listed,
                    metadata,
                    first_seen_at: first_seen_at(id, prior, &mut first_seen, listed, now)?,
                    points: ranking["points"].as_i64(),
                    readiness: ranking["readiness"].as_str().map(str::to_owned),
                },
            );
        }
    }
    let retained = existing
        .keys()
        .filter_map(|id| old.get(id).map(|entry| (id.clone(), entry.clone())))
        .collect();
    Ok(MergedCatalogue {
        items,
        first_seen,
        retained,
    })
}
