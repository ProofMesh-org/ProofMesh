//! #726 slice 4: automatic gap import from the main site's read-only
//! `research/gaps.json` snapshot.
//!
//! The catalogue-status listing only carries `id`/`proved`; the full gaps
//! document is published by the main site and carries the complete public
//! contract (`id`/`module`/`statement`/`imports`) plus the selection signals
//! (`program`/`track`/`points_base`). This module parses that document through
//! the same [`pm_domain::goldbach_gap::public_gap`] boundary used by the
//! selective import path, filters by operator-configured selectors, and stages
//! tasks through the shared importer. It never writes when no selector is
//! configured and never touches existing tasks.
use super::import;
use crate::{DataError, PgPoolHandle};
use pm_domain::goldbach_gap::{public_gap, PublicGap};
use serde_json::Value;
use std::collections::BTreeSet;

/// Runtime switch (`{"enabled": true}`), default off. Without it the loop only
/// refreshes the discovery health snapshot.
pub const AUTO_IMPORT_SWITCH: &str = "goldbach_auto_import_enabled";
/// Result document of the last auto-import pass.
pub const AUTO_IMPORT_STATE_KEY: &str = "goldbach_auto_import_state";
/// Hard cap for one pass, regardless of configuration.
pub const MAX_AUTO_IMPORT_PER_TICK: usize = 200;

/// One parsed gap from the full main-site snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct GapCandidate {
    pub gap: PublicGap,
    pub program: String,
    pub track: Option<String>,
    pub points_base: Option<f64>,
}

/// Operator selection policy. Every empty selector means "nothing matches":
/// fail closed unless at least one selector or the minimum priority is set.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportPolicy {
    pub programs: Vec<String>,
    pub tracks: Vec<String>,
    pub min_points_base: f64,
    pub max_per_tick: usize,
}

/// Persist the last auto-import pass result. A replica that committed a NEWER
/// pass (monotonic `last_run_at`) must not be overwritten by an older, slower
/// one: the stored `last_run_at` is read first and the write only proceeds
/// when the incoming pass is not older. Errors are logged, never swallowed
/// silently.
pub async fn save_auto_import_state(pool: &PgPoolHandle, state: &Value) {
    let payload = state.to_string();
    let incoming_at = state
        .get("last_run_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.);
    for attempt in 0..3 {
        let Ok(mut tx) = pool.begin_read_write().await else {
            tracing::warn!(target: "goldbach.sync", attempt, "auto-import state: begin failed");
            return;
        };
        let existing: Option<(String, i64)> = match sqlx::query_as(
            "SELECT value, version FROM runtime_settings WHERE name=$1 FOR UPDATE",
        )
        .bind(AUTO_IMPORT_STATE_KEY)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(row) => row,
            Err(error) => {
                tracing::warn!(target: "goldbach.sync", %error, attempt, "auto-import state: read failed");
                return;
            }
        };
        if let Some((raw, _version)) = &existing {
            if let Ok(stored) = serde_json::from_str::<Value>(raw) {
                let stored_at = stored
                    .get("last_run_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.);
                if stored_at > incoming_at {
                    // A newer pass already landed; keep it.
                    let _ = tx.commit().await;
                    return;
                }
            }
        }
        let written = match &existing {
            None => sqlx::query(
                "INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)",
            )
            .bind(AUTO_IMPORT_STATE_KEY)
            .bind(&payload)
            .execute(&mut *tx)
            .await
            .is_ok(),
            Some((_, version)) => sqlx::query(
                "UPDATE runtime_settings SET value=$2,version=version+1 WHERE name=$1 AND version=$3",
            )
            .bind(AUTO_IMPORT_STATE_KEY)
            .bind(&payload)
            .bind(version)
            .execute(&mut *tx)
            .await
            .map(|done| done.rows_affected() == 1)
            .unwrap_or(false),
        };
        if written && tx.commit().await.is_ok() {
            return;
        }
    }
    tracing::warn!(target: "goldbach.sync", "auto-import state: could not persist after 3 attempts");
}

impl ImportPolicy {
    pub fn has_selector(&self) -> bool {
        !self.programs.is_empty() || !self.tracks.is_empty() || self.min_points_base > 0.
    }

    pub fn allows(&self, candidate: &GapCandidate) -> bool {
        if !self.has_selector() {
            return false;
        }
        if !self.programs.is_empty() && !self.programs.iter().any(|p| p == &candidate.program) {
            return false;
        }
        if !self.tracks.is_empty()
            && !candidate
                .track
                .as_deref()
                .is_some_and(|t| self.tracks.iter().any(|want| want == t))
        {
            return false;
        }
        if self.min_points_base > 0. && candidate.points_base.unwrap_or(0.) < self.min_points_base {
            return false;
        }
        true
    }
}

/// The import invariants `import::Plan::new` enforces but `public_gap` does
/// not: no self-import, bounded and well-formed module names, and a bounded
/// `L-...` task id. Reuse the same predicates so an auto-imported gap cannot
/// violate what the interactive importer requires.
fn validate_candidate(gap: &pm_domain::goldbach_gap::PublicGap) -> Result<(), DataError> {
    if gap.task_id.len() > 200 || !pm_domain::is_goldbach_gap_id(&gap.task_id) {
        return Err(DataError::Conflict("invalid goldbach task id".into()));
    }
    for name in &gap.imports {
        if name == &gap.module_name || pm_domain::validate_import_module(name).is_err() {
            return Err(DataError::Conflict("invalid import module".into()));
        }
    }
    Ok(())
}

/// Parse the full `research/gaps.json` document. A row that fails the public
/// contract is skipped and counted; duplicate ids are skipped and counted.
pub fn parse_gaps_file(doc: &Value) -> Result<(Vec<GapCandidate>, u64), DataError> {
    let rows = doc["gaps"]
        .as_array()
        .ok_or_else(|| DataError::Conflict("incomplete gaps document".into()))?;
    let mut out = Vec::with_capacity(rows.len());
    let mut seen = BTreeSet::new();
    let mut invalid = 0u64;
    for row in rows {
        // An already-solved gap is not an open gap: the discovery snapshot
        // excludes it from `open_gaps`, so it must never be auto-imported
        // either (review blocking 1).
        if row["proved"].as_bool() == Some(true) {
            continue;
        }
        let Ok(gap) = public_gap(row) else {
            invalid += 1;
            continue;
        };
        if !seen.insert(gap.task_id.clone()) {
            invalid += 1;
            continue;
        }
        if validate_candidate(&gap).is_err() {
            invalid += 1;
            continue;
        }
        let program = row["program"].as_str().unwrap_or_default().to_string();
        let track = row["track"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let points_base = row["points_base"].as_f64().filter(|v| v.is_finite());
        out.push(GapCandidate {
            gap,
            program,
            track,
            points_base,
        });
    }
    Ok((out, invalid))
}

/// What one auto-import pass did. `created` lists newly staged task ids.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutoImportReport {
    pub created: Vec<String>,
    pub eligible: u64,
    pub skipped_existing: u64,
    pub skipped_invalid: u64,
    pub capped: u64,
}

/// Parse the full document, filter by policy, and stage up to
/// `max_per_tick` missing tasks through the shared importer. Existing tasks
/// are never modified; conflicting frozen tasks abort the transaction.
pub async fn run_goldbach_auto_import(
    pool: &PgPoolHandle,
    doc: &Value,
    now: f64,
    policy: &ImportPolicy,
) -> Result<AutoImportReport, DataError> {
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid import time".into()));
    }
    let (candidates, invalid) = parse_gaps_file(doc)?;
    let mut allowed: Vec<&GapCandidate> = candidates.iter().filter(|c| policy.allows(c)).collect();
    allowed.sort_by(|a, b| {
        b.points_base
            .unwrap_or(0.)
            .total_cmp(&a.points_base.unwrap_or(0.))
            .then_with(|| a.gap.task_id.cmp(&b.gap.task_id))
    });
    let ids: Vec<&str> = allowed.iter().map(|c| c.gap.task_id.as_str()).collect();
    // One write transaction holding the schema advisory lock: both the
    // "already imported" read and the task creation happen under the lock, so
    // concurrent replicas cannot count the same pass against a stale snapshot.
    let mut tx = pool.begin_read_write().await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtext(current_schema())),
                pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
    )
    .execute(&mut *tx)
    .await?;
    let existing: Vec<String> = if ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_scalar("SELECT task_id FROM tasks WHERE task_id=ANY($1::text[])")
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?
    };
    let existing: BTreeSet<String> = existing.into_iter().collect();
    let missing: Vec<&GapCandidate> = allowed
        .iter()
        .copied()
        .filter(|c| !existing.contains(&c.gap.task_id))
        .collect();
    let eligible = missing.len() as u64;
    let cap = policy.max_per_tick.min(MAX_AUTO_IMPORT_PER_TICK);
    let selected: Vec<&GapCandidate> = missing.into_iter().take(cap).collect();
    let capped = eligible.saturating_sub(selected.len() as u64);
    let mut created = Vec::with_capacity(selected.len());
    for candidate in selected {
        if import::stage(&mut tx, &candidate.gap, now).await? {
            created.push(candidate.gap.task_id.clone());
        }
    }
    tx.commit().await?;
    Ok(AutoImportReport {
        created,
        eligible,
        skipped_existing: allowed.len() as u64 - eligible,
        skipped_invalid: invalid,
        capped,
    })
}

/// Runtime switch value convention shared with the reflux/breaker loops.
pub fn parse_auto_import_switch(value: &str) -> bool {
    serde_json::from_str::<Value>(value)
        .ok()
        .and_then(|doc| doc.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub async fn goldbach_auto_import_enabled(pool: &PgPoolHandle) -> Result<bool, DataError> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(AUTO_IMPORT_SWITCH)
            .fetch_optional(pool.pool())
            .await?;
    Ok(row
        .as_deref()
        .map(parse_auto_import_switch)
        .unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(id: &str, program: &str, track: Option<&str>, points: Option<f64>) -> Value {
        let mut v = json!({
            "id": id,
            "module": "Conjectures.Goldbach.PrimeWeightExtraction",
            "statement": "∀ n : ℕ, n = n",
            "imports": ["Mathlib.Tactic"],
            "program": program,
        });
        if let Some(t) = track {
            v["track"] = json!(t);
        }
        if let Some(p) = points {
            v["points_base"] = json!(p);
        }
        v
    }

    #[test]
    fn parse_reads_full_contract_and_rejects_bad_rows() {
        let doc = json!({"gaps":[
            row("L-goldbach-a", "foundation", Some("t1"), Some(12.5)),
            row("Bad-ID", "foundation", None, None),
            {"id": "L-goldbach-b", "module": "not a module", "statement": "∀ n : ℕ, n = n"},
        ]});
        let (cands, invalid) = parse_gaps_file(&doc).unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(invalid, 2);
        assert_eq!(cands[0].program, "foundation");
        assert_eq!(cands[0].track.as_deref(), Some("t1"));
        assert_eq!(cands[0].points_base, Some(12.5));
    }

    #[test]
    fn policy_fails_closed_without_selectors() {
        let c = GapCandidate {
            gap: public_gap(&row("L-goldbach-a", "foundation", None, None)).unwrap(),
            program: "foundation".into(),
            track: None,
            points_base: None,
        };
        let empty = ImportPolicy {
            programs: vec![],
            tracks: vec![],
            min_points_base: 0.,
            max_per_tick: 10,
        };
        assert!(!empty.allows(&c));
        let by_program = ImportPolicy {
            programs: vec!["foundation".into()],
            ..empty.clone()
        };
        assert!(by_program.allows(&c));
        let by_track = ImportPolicy {
            programs: vec![],
            tracks: vec!["other".into()],
            ..empty.clone()
        };
        assert!(!by_track.allows(&c));
        let by_points = ImportPolicy {
            programs: vec![],
            tracks: vec![],
            min_points_base: 1.,
            max_per_tick: 10,
        };
        assert!(!by_points.allows(&c));
    }

    #[test]
    fn switch_defaults_off_and_requires_enabled_true() {
        assert!(!parse_auto_import_switch("{}"));
        assert!(!parse_auto_import_switch("{\"enabled\": false}"));
        assert!(parse_auto_import_switch("{\"enabled\": true}"));
        assert!(!parse_auto_import_switch("not json"));
    }
}
