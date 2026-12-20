//! #726 slice 1: periodic incremental gap discovery for the Goldbach host
//! catalogue.
//!
//! The catalogue-status listing is the only upstream read here: one request
//! per scan, no per-detail fetches, so the discovery loop stays inside the
//! site's rate-limit contract (the detail endpoint must not be scanned).
//! The pass diffs the upstream `gaps` array against local tasks, persists the
//! discovered-missing list and a small health snapshot under
//! [`HEALTH_KEY`], and never writes business rows. Task creation remains the
//! authenticated selective-import path ([`super::import`]); this module only
//! makes discovery visible and tiered so that path has a bounded, queryable
//! selection basis.
use crate::{DataError, PgPoolHandle, PgRepositories, RuntimeSettingsRepository};
use async_trait::async_trait;
use pm_domain::is_goldbach_gap_id;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// `runtime_settings` key holding the health snapshot document.
pub const HEALTH_KEY: &str = "goldbach_sync_health";
/// Snapshot document version; a future writer's version is rejected, not merged.
pub const SNAPSHOT_VERSION: u8 = 1;
/// Persisted discovered-item cap. The current catalogue scale (~1.5k) fits;
/// `truncated` records when a larger catalogue exceeds it.
pub const MAX_MISSING_ITEMS: usize = 2000;
/// "Today" counters use a rolling 24h window (no timezone assumption).
pub const DAY_SECONDS: f64 = 86_400.;

/// Tier labels for discovered gaps.
pub const STAGE_CANDIDATE: &str = "candidate";
pub const STAGE_OBSERVE: &str = "observe";

/// One gap row of a catalogue-status response. The incremental listing only
/// guarantees `id` and `proved`; `statement_sha256` is optional drift signal.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogueGap {
    pub id: String,
    pub proved: bool,
    pub statement_sha256: Option<String>,
}

/// One discovered gap that is open upstream but absent locally.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredGap {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement_sha256: Option<String>,
    pub stage: String,
    pub first_seen_at: f64,
    pub last_seen_at: f64,
}

/// Persisted health snapshot document (also the wire shape of the read route).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncHealthSnapshot {
    pub schema_version: u8,
    /// Unix seconds of the last successful scan; 0 before the first success.
    pub scanned_at: f64,
    /// Unix seconds of the last scan attempt (success or failure).
    pub last_attempt_at: f64,
    /// Upstream catalogue revision reported by the CLI, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalogue_revision: Option<String>,
    /// Open (not proved) gaps in the last successful catalogue.
    pub open_gaps: u64,
    /// Catalogue gaps (any state) that exist locally.
    pub imported_gaps: u64,
    /// Open upstream gaps with no local task.
    pub missing_total: u64,
    /// Discovered gaps matching the staging allow-list.
    pub candidates: u64,
    /// Gap ids skipped as malformed during the last parse.
    pub invalid_skipped: u64,
    /// True when `missing_total` exceeds the persisted item cap.
    pub truncated: bool,
    pub missing_items: Vec<DiscoveredGap>,
    /// Last failure detail; null after a successful scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Longest outstanding rate-limit deadline, 0 when clear.
    pub retry_after: f64,
    /// Shared cadence, extended to cover the reader timeout while a scan is
    /// in flight. A crashed scanner cannot block another replica forever.
    #[serde(default)]
    pub next_scan_at: f64,
}

impl SyncHealthSnapshot {
    /// Parse a stored document. Unknown versions and malformed shapes are
    /// rejected so a future writer cannot be silently downgraded.
    pub fn read(raw: &Value) -> Option<Self> {
        if raw.get("schema_version").and_then(Value::as_u64)? != SNAPSHOT_VERSION as u64 {
            return None;
        }
        serde_json::from_value(raw.clone()).ok()
    }
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
    /// Empty document for a Host that has never scanned.
    pub fn empty() -> Self {
        Self {
            schema_version: SNAPSHOT_VERSION,
            scanned_at: 0.,
            last_attempt_at: 0.,
            catalogue_revision: None,
            open_gaps: 0,
            imported_gaps: 0,
            missing_total: 0,
            candidates: 0,
            invalid_skipped: 0,
            truncated: false,
            missing_items: Vec::new(),
            last_error: None,
            retry_after: 0.,
            next_scan_at: 0.,
        }
    }
}

/// Parse the `gaps` array of a catalogue-status response. Identity is strict
/// (bounded official gap ids, no duplicates, boolean `proved`); a malformed
/// row is skipped and counted instead of failing the whole discovery pass.
pub fn parse_catalogue_gaps(catalogue: &Value) -> Result<(Vec<CatalogueGap>, u64), DataError> {
    let rows = catalogue["gaps"]
        .as_array()
        .ok_or_else(|| DataError::Conflict("incomplete catalogue".into()))?;
    let mut gaps = Vec::with_capacity(rows.len());
    let mut seen = std::collections::BTreeSet::new();
    let mut invalid = 0u64;
    for row in rows {
        let id = row["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 200 && is_goldbach_gap_id(id));
        let proved = row["proved"].as_bool();
        let Some(id) = id else {
            invalid = invalid
                .checked_add(1)
                .ok_or_else(|| DataError::Conflict("catalogue overflow".into()))?;
            continue;
        };
        let Some(proved) = proved else {
            invalid = invalid
                .checked_add(1)
                .ok_or_else(|| DataError::Conflict("catalogue overflow".into()))?;
            continue;
        };
        if !seen.insert(id) {
            return Err(DataError::Conflict("duplicate catalogue gap".into()));
        }
        let statement_sha256 = row["statement_sha256"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .map(str::to_owned);
        gaps.push(CatalogueGap {
            id: id.to_owned(),
            proved,
            statement_sha256,
        });
    }
    Ok((gaps, invalid))
}

/// Tier one discovered gap. A non-empty allow-list marks staging candidates
/// by id prefix; everything else stays observation-only. The allow-list is
/// operator config, never derived from upstream content.
pub fn stage_of(id: &str, allow: &[String]) -> &'static str {
    if allow.is_empty() {
        return STAGE_OBSERVE;
    }
    if allow
        .iter()
        .any(|prefix| !prefix.is_empty() && id.starts_with(prefix.as_str()))
    {
        STAGE_CANDIDATE
    } else {
        STAGE_OBSERVE
    }
}

/// Merge one scan's discovered gaps into the previous snapshot's items,
/// preserving `first_seen_at` for gaps that stay missing and dropping ids
/// that are no longer missing. Deterministic id order, capped size.
pub fn merge_discovered(
    previous: &SyncHealthSnapshot,
    gaps: &[CatalogueGap],
    open: bool,
    allow: &[String],
    now: f64,
) -> (Vec<DiscoveredGap>, u64, bool) {
    let mut prior: BTreeMap<&str, &DiscoveredGap> = previous
        .missing_items
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect();
    let mut items = Vec::new();
    let mut candidates = 0u64;
    for gap in gaps {
        // `open` selects the openness to keep: discovery passes `true` and
        // keeps only unproved (open) gaps.
        if gap.proved == open {
            continue;
        }
        let stage = stage_of(&gap.id, allow);
        if stage == STAGE_CANDIDATE {
            candidates = candidates.saturating_add(1);
        }
        let first_seen_at = prior
            .remove(gap.id.as_str())
            .map_or(now, |old| old.first_seen_at);
        items.push(DiscoveredGap {
            id: gap.id.clone(),
            statement_sha256: gap.statement_sha256.clone(),
            stage: stage.to_owned(),
            first_seen_at,
            last_seen_at: now,
        });
    }
    items.sort_by(|a, b| a.id.cmp(&b.id));
    let truncated = items.len() > MAX_MISSING_ITEMS;
    items.truncate(MAX_MISSING_ITEMS);
    (items, candidates, truncated)
}

/// Outcome of one discovery pass.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanReport {
    pub scanned_at: f64,
    pub catalogue_revision: Option<String>,
    pub open_gaps: u64,
    pub imported_gaps: u64,
    pub missing_total: u64,
    pub candidates: u64,
    pub invalid_skipped: u64,
    pub truncated: bool,
    pub persisted_items: usize,
}

/// The local projection used by discovery. Settings and local task reads
/// finish before or after the upstream call, never across it.
#[async_trait]
pub trait DiscoveryRepository: RuntimeSettingsRepository {
    async fn imported_task_ids(&self, ids: &[&str]) -> Result<BTreeSet<String>, DataError>;
}

#[async_trait]
impl DiscoveryRepository for PgRepositories {
    async fn imported_task_ids(&self, ids: &[&str]) -> Result<BTreeSet<String>, DataError> {
        let local: Vec<String> =
            sqlx::query_scalar("SELECT task_id FROM tasks WHERE task_id=ANY($1::text[])")
                .bind(ids)
                .fetch_all(self.pool.pool())
                .await?;
        Ok(local.into_iter().collect())
    }
}

/// A settings version is the fencing token for exactly one catalogue read.
/// Keep the snapshot used for first-seen timestamps at the same version.
#[derive(Debug)]
pub struct ScanAttempt {
    previous: SyncHealthSnapshot,
    version: i64,
    now: f64,
    next_scan_at: f64,
}

#[derive(Debug)]
pub enum ScanAdmission {
    Deferred { until: f64, retry_after: f64 },
    Ready(ScanAttempt),
}

const MAX_CAS_ATTEMPTS: usize = 3;

fn validate_time(now: f64) -> Result<(), DataError> {
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid scan time".into()));
    }
    Ok(())
}

/// Acquire the next eligible scan before contacting the upstream. A
/// simultaneous first insert or update can have only one CAS winner.
pub async fn claim_goldbach_sync_scan(
    repo: &impl RuntimeSettingsRepository,
    now: f64,
    local_retry_after: f64,
    interval: Duration,
    reader_timeout: Duration,
) -> Result<ScanAdmission, DataError> {
    validate_time(now)?;
    if interval.is_zero() {
        return Err(DataError::Query("invalid discovery interval".into()));
    }
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut previous, version) = load_snapshot_doc(repo).await?;
        let retry_after = previous.retry_after.max(local_retry_after);
        let until = retry_after
            .max(previous.next_scan_at)
            .max(previous.last_attempt_at);
        if now < until {
            return Ok(ScanAdmission::Deferred { until, retry_after });
        }
        previous.last_attempt_at = now;
        previous.next_scan_at = now + interval.max(reader_timeout).as_secs_f64();
        match save_snapshot(repo, version, &previous).await {
            Ok(version) => {
                return Ok(ScanAdmission::Ready(ScanAttempt {
                    previous,
                    version,
                    now,
                    next_scan_at: now + interval.as_secs_f64(),
                }))
            }
            Err(DataError::Conflict(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(DataError::Conflict("discovery claim changed".into()))
}

/// Commit a supplied catalogue without performing any upstream I/O. Background
/// callers must obtain a claim *before* reading and complete that exact claim.
pub async fn run_goldbach_sync_scan(
    pool: &PgPoolHandle,
    catalogue: &Value,
    now: f64,
    allow: &[String],
) -> Result<ScanReport, DataError> {
    validate_time(now)?;
    let repo = PgRepositories::new(pool.clone());
    let (previous, version) = load_snapshot_doc(&repo).await?;
    if now
        < previous
            .last_attempt_at
            .max(previous.retry_after)
            .max(previous.next_scan_at)
    {
        return Err(DataError::Conflict(
            "stale or deferred discovery result".into(),
        ));
    }
    ScanAttempt {
        previous,
        version,
        now,
        next_scan_at: 0.,
    }
    .complete(&repo, catalogue, allow)
    .await
}

impl ScanAttempt {
    /// Never retry a stale success against a fresh version. Doing so could
    /// discard a 429 received while the catalogue was being read.
    pub async fn complete(
        &self,
        repo: &impl DiscoveryRepository,
        catalogue: &Value,
        allow: &[String],
    ) -> Result<ScanReport, DataError> {
        let now = self.now;
        let (gaps, invalid_skipped) = parse_catalogue_gaps(catalogue)?;
        let catalogue_revision = catalogue["catalogue_revision"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .map(str::to_owned);
        let ids: Vec<&str> = gaps.iter().map(|gap| gap.id.as_str()).collect();
        let local = repo.imported_task_ids(&ids).await?;
        let open_gaps = gaps.iter().filter(|gap| !gap.proved).count() as u64;
        let imported_gaps = gaps
            .iter()
            .filter(|gap| !gap.proved && local.contains(&gap.id))
            .count() as u64;
        let discovered: Vec<CatalogueGap> = gaps
            .iter()
            .filter(|gap| !gap.proved && !local.contains(&gap.id))
            .cloned()
            .collect();
        let missing_total = discovered.len() as u64;

        let (items, candidates, truncated) =
            merge_discovered(&self.previous, &discovered, true, allow, now);
        let snapshot = SyncHealthSnapshot {
            schema_version: SNAPSHOT_VERSION,
            scanned_at: now,
            last_attempt_at: now,
            catalogue_revision,
            open_gaps,
            imported_gaps,
            missing_total,
            candidates,
            invalid_skipped,
            truncated,
            missing_items: items,
            last_error: None,
            retry_after: 0.,
            next_scan_at: self.next_scan_at,
        };
        save_snapshot(repo, self.version, &snapshot).await?;
        Ok(ScanReport {
            scanned_at: now,
            catalogue_revision: snapshot.catalogue_revision,
            open_gaps,
            imported_gaps,
            missing_total,
            candidates,
            invalid_skipped,
            truncated,
            persisted_items: snapshot.missing_items.len(),
        })
    }

    pub async fn fail(
        &self,
        repo: &impl RuntimeSettingsRepository,
        error: &str,
        retry_after: f64,
    ) -> Result<f64, DataError> {
        persist_failure(repo, error, retry_after, self.now, Some(self)).await
    }
}

/// Record an independently observed failure without replacing the last
/// successful catalogue or shortening another replica's retry deadline.
pub async fn record_goldbach_sync_error(
    pool: &PgPoolHandle,
    error: &str,
    retry_after: f64,
    now: f64,
) -> Result<(), DataError> {
    persist_failure(
        &PgRepositories::new(pool.clone()),
        error,
        retry_after,
        now,
        None,
    )
    .await
    .map(|_| ())
}

async fn persist_failure(
    repo: &impl RuntimeSettingsRepository,
    error: &str,
    retry_after: f64,
    now: f64,
    claim: Option<&ScanAttempt>,
) -> Result<f64, DataError> {
    validate_time(now)?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut snapshot, version) = load_snapshot_doc(repo).await?;
        let stale = now < snapshot.last_attempt_at || claim.is_some_and(|c| c.version != version);
        let extends = retry_after.is_finite()
            && retry_after > now.max(snapshot.last_attempt_at).max(snapshot.retry_after);
        // An obsolete result can only extend a still-relevant rate limit.
        // It cannot release a newer claim or roll back attempt metadata.
        if !extends && (stale || now < snapshot.retry_after) {
            return Ok(snapshot.retry_after);
        }
        if !stale {
            snapshot.last_attempt_at = now;
            if let Some(claim) = claim {
                snapshot.next_scan_at = claim.next_scan_at;
            }
        }
        snapshot.last_error = Some(error.chars().take(500).collect());
        snapshot.retry_after = if extends { retry_after } else { 0. };
        match save_snapshot(repo, version, &snapshot).await {
            Ok(_) => return Ok(snapshot.retry_after),
            Err(DataError::Conflict(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(DataError::Conflict(
        "discovery failure update changed".into(),
    ))
}

/// Read-only inspection. The Host uses the versioned claim on every tick.
pub async fn goldbach_sync_health_retry_after(pool: &PgPoolHandle) -> Result<f64, DataError> {
    Ok(load_snapshot_doc(&PgRepositories::new(pool.clone()))
        .await?
        .0
        .retry_after)
}

async fn load_snapshot_doc(
    repo: &impl RuntimeSettingsRepository,
) -> Result<(SyncHealthSnapshot, i64), DataError> {
    let Some(row) = repo.read_runtime_setting(HEALTH_KEY).await? else {
        return Ok((SyncHealthSnapshot::empty(), 0));
    };
    let value: Value = serde_json::from_str(&row.value_json)
        .map_err(|_| DataError::Decode("invalid sync health document".into()))?;
    let snapshot = SyncHealthSnapshot::read(&value)
        .ok_or_else(|| DataError::Decode("unknown sync health version".into()))?;
    Ok((snapshot, row.version))
}

async fn save_snapshot(
    repo: &impl RuntimeSettingsRepository,
    version: i64,
    snapshot: &SyncHealthSnapshot,
) -> Result<i64, DataError> {
    let payload = serde_json::to_string(snapshot)
        .map_err(|_| DataError::Decode("invalid sync health document".into()))?;
    Ok(repo
        .save_runtime_setting_cas(HEALTH_KEY, version, &payload)
        .await?
        .version)
}

/// Read-side repository boundary for `GET /api/goldbach/sync-health`. The
/// snapshot is written by the discovery loop; this method only reads it and
/// adds rolling-window local counters. It never contacts the upstream.
#[async_trait]
pub trait GoldbachSyncHealthRepository: Send + Sync {
    async fn goldbach_sync_health(&self, now: f64) -> Result<Value, DataError>;
}

#[async_trait]
impl GoldbachSyncHealthRepository for crate::repo::PgRepositories {
    async fn goldbach_sync_health(&self, now: f64) -> Result<Value, DataError> {
        if !now.is_finite() || now < 0. {
            return Err(DataError::Query("invalid health time".into()));
        }
        let (snapshot, _) = load_snapshot_doc(self).await?;
        let mut tx = self.pool.begin_read_only().await?;
        let (created, paused): (i64, i64) = sqlx::query_as(
            "SELECT
               (SELECT count(*) FROM task_notes WHERE kind='goldbach_created' AND created_at>$1),
               (SELECT count(*) FROM task_notes WHERE kind='goldbach_grace_period' AND created_at>$1)",
        )
        .bind(now - DAY_SECONDS)
        .fetch_one(&mut *tx)
        .await?;
        let auto_state: Option<String> =
            sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
                .bind(super::autofill::AUTO_IMPORT_STATE_KEY)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let mut payload = snapshot.to_value();
        payload["created_last_24h"] = json!(created);
        payload["paused_last_24h"] = json!(paused);
        payload["scanned_age_seconds"] = json!((if snapshot.scanned_at > 0. {
            now - snapshot.scanned_at
        } else {
            -1.
        })
        .max(-1.));
        // #726 slice 4: explicit sync-lag minutes and catalogue coverage.
        // Unknown values are null, not zero, so a dead loop is never shown as
        // a healthy zero lag or a 0% coverage of a missing catalogue.
        payload["sync_lag_minutes"] = if snapshot.scanned_at > 0. {
            json!(((now - snapshot.scanned_at).max(0.)) / 60.)
        } else {
            Value::Null
        };
        payload["coverage_ratio"] = if snapshot.open_gaps > 0 {
            json!(snapshot.imported_gaps as f64 / snapshot.open_gaps as f64)
        } else {
            Value::Null
        };
        payload["auto_import"] = auto_state
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null);
        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn gap(id: &str, proved: bool) -> CatalogueGap {
        CatalogueGap {
            id: id.into(),
            proved,
            statement_sha256: None,
        }
    }

    #[test]
    fn parse_requires_gaps_array_and_boolean_proved() {
        assert!(parse_catalogue_gaps(&json!({})).is_err());
        let (gaps, invalid) = parse_catalogue_gaps(&json!({"gaps":[
            {"id":"L-a","proved":false},
            {"id":"L-b","proved":true,"statement_sha256":"ab"},
            {"id":"Bad","proved":false},
            {"id":"L-c","proved":"yes"},
            {"id":"","proved":false}
        ]}))
        .unwrap();
        assert_eq!(invalid, 3);
        assert_eq!(gaps.len(), 2);
        assert_eq!(gaps[1].statement_sha256.as_deref(), Some("ab"));
    }

    #[test]
    fn parse_rejects_duplicate_ids() {
        assert!(parse_catalogue_gaps(&json!({"gaps":[
            {"id":"L-a","proved":false},{"id":"L-a","proved":true}
        ]}))
        .is_err());
    }

    #[test]
    fn stage_allowlist_marks_candidates_only() {
        let allow = vec!["L-goldbach-linnik-".to_string()];
        assert_eq!(stage_of("L-goldbach-linnik-a", &allow), STAGE_CANDIDATE);
        assert_eq!(stage_of("L-goldbach-other", &allow), STAGE_OBSERVE);
        // Empty allow-list keeps everything observation-only.
        assert_eq!(stage_of("L-goldbach-linnik-a", &[]), STAGE_OBSERVE);
    }

    #[test]
    fn merge_preserves_first_seen_and_drops_reappeared() {
        let previous = SyncHealthSnapshot {
            missing_items: vec![
                DiscoveredGap {
                    id: "L-stay".into(),
                    statement_sha256: None,
                    stage: STAGE_OBSERVE.into(),
                    first_seen_at: 100.,
                    last_seen_at: 100.,
                },
                DiscoveredGap {
                    id: "L-gone".into(),
                    statement_sha256: None,
                    stage: STAGE_OBSERVE.into(),
                    first_seen_at: 100.,
                    last_seen_at: 200.,
                },
            ],
            ..SyncHealthSnapshot::empty()
        };
        let gaps = vec![gap("L-new", false), gap("L-stay", false)];
        let (items, candidates, _truncated) = merge_discovered(&previous, &gaps, true, &[], 300.);
        assert_eq!(candidates, 0);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "L-new");
        assert_eq!(items[0].first_seen_at, 300.);
        assert_eq!(items[1].id, "L-stay");
        assert_eq!(items[1].first_seen_at, 100.);
        assert_eq!(items[1].last_seen_at, 300.);
    }

    #[test]
    fn merge_counts_candidates_and_truncates() {
        let allow = vec!["L-cand-".to_string()];
        let gaps: Vec<CatalogueGap> = (0..MAX_MISSING_ITEMS + 5)
            .map(|i| gap(&format!("L-cand-{i:05}"), false))
            .collect();
        let (items, candidates, truncated) =
            merge_discovered(&SyncHealthSnapshot::empty(), &gaps, true, &allow, 1.);
        assert_eq!(candidates, (MAX_MISSING_ITEMS + 5) as u64);
        assert!(truncated);
        assert_eq!(items.len(), MAX_MISSING_ITEMS);
    }

    struct PgCleanup {
        admin: PgPoolHandle,
        pool: PgPoolHandle,
        schema: String,
    }

    impl PgCleanup {
        async fn finish(self) {
            self.pool.close().await;
            sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
                .execute(self.admin.pool())
                .await
                .unwrap();
            self.admin.close().await;
        }
    }

    fn test_dsn() -> Option<String> {
        let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
        match std::env::var("PROOFMESH_DATABASE_URL") {
            Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
            _ if required => {
                panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
            }
            _ => None,
        }
    }

    async fn pg_fixture() -> Option<(PgRepositories, PgCleanup)> {
        let dsn = test_dsn()?;
        let admin = PgPoolHandle::connect(&crate::PgPoolConfig::new(&dsn))
            .await
            .unwrap();
        let id: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(admin.pool())
            .await
            .unwrap();
        let schema = format!("pm_sync_scan_{id}");
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(admin.pool())
            .await
            .unwrap();
        let pool = PgPoolHandle::connect(&crate::PgPoolConfig::new(&dsn).with_schema(&schema))
            .await
            .unwrap();
        crate::apply_schema_migrations(
            &pool,
            &crate::load_schema_bundle().unwrap(),
            1_700_000_000.,
        )
        .await
        .unwrap();
        let repo = PgRepositories::new(pool.clone());
        let cleanup = PgCleanup {
            admin,
            pool,
            schema,
        };
        Some((repo, cleanup))
    }

    async fn claim(repo: &PgRepositories, now: f64) -> ScanAttempt {
        let admission = claim_goldbach_sync_scan(
            repo,
            now,
            0.,
            Duration::from_secs(60),
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        let ScanAdmission::Ready(attempt) = admission else {
            panic!("expected an eligible scan at {now}");
        };
        attempt
    }

    #[tokio::test]
    async fn stale_success_cannot_erase_a_newer_429_or_replace_the_last_good_catalogue() {
        let Some((repo, cleanup)) = pg_fixture().await else {
            return;
        };
        let good = json!({"catalogue_revision": "good", "gaps": [{"id":"L-good","proved":false}]});
        claim(&repo, 100.)
            .await
            .complete(&repo, &good, &[])
            .await
            .unwrap();
        let old = claim(&repo, 160.).await;
        let newer = claim(&repo, 280.).await; // prior reader's claim expired
        assert_eq!(newer.fail(&repo, "rate_limited", 600.).await.unwrap(), 600.);
        let before = load_snapshot_doc(&repo).await.unwrap();
        assert_eq!(before.0.retry_after, 600.);
        assert_eq!(before.0.scanned_at, 100.);
        assert_eq!(before.0.last_attempt_at, 280.);
        assert_eq!(before.0.catalogue_revision.as_deref(), Some("good"));
        let late = old.complete(&repo, &json!({"gaps":[]}), &[]).await;
        assert!(matches!(late, Err(DataError::Conflict(_))));
        // The Host records scan errors as well. Neither that write nor a
        // shorter delayed 429 may alter the new snapshot or its version.
        assert_eq!(old.fail(&repo, "stale", 0.).await.unwrap(), 600.);
        assert_eq!(old.fail(&repo, "rate_limited", 500.).await.unwrap(), 600.);
        assert_eq!(load_snapshot_doc(&repo).await.unwrap(), before);
        claim(&repo, 600.)
            .await
            .complete(&repo, &good, &[])
            .await
            .unwrap();
        let (after, _) = load_snapshot_doc(&repo).await.unwrap();
        assert_eq!(after.retry_after, 0.);
        assert!(after.last_error.is_none());
        assert_eq!(after.missing_items[0].first_seen_at, 100.);
        cleanup.finish().await;
    }

    #[tokio::test]
    async fn a_late_429_can_only_extend_backoff_and_never_rewind_newer_success() {
        let Some((repo, cleanup)) = pg_fixture().await else {
            return;
        };
        let old = claim(&repo, 100.).await;
        claim(&repo, 220.)
            .await
            .complete(&repo, &json!({"gaps":[]}), &[])
            .await
            .unwrap();
        assert_eq!(old.fail(&repo, "rate_limited", 400.).await.unwrap(), 400.);
        for deadline in [0., 350., f64::NAN] {
            assert_eq!(
                persist_failure(&repo, "unavailable", deadline, 230., None)
                    .await
                    .unwrap(),
                400.
            );
        }
        let (snapshot, _) = load_snapshot_doc(&repo).await.unwrap();
        assert_eq!(snapshot.last_attempt_at, 220.);
        assert_eq!(snapshot.scanned_at, 220.);
        assert_eq!(snapshot.next_scan_at, 280.);
        assert_eq!(snapshot.last_error.as_deref(), Some("rate_limited"));
        assert_eq!(snapshot.retry_after, 400.);
        cleanup.finish().await;
    }

    #[tokio::test]
    async fn abandoned_scan_blocks_duplicates_until_its_bounded_timeout() {
        let Some((repo, cleanup)) = pg_fixture().await else {
            return;
        };
        let replica = repo.clone();
        let _lost = claim(&repo, 100.).await;
        for now in [100., 160., 219.] {
            assert!(matches!(
                claim_goldbach_sync_scan(
                    &replica,
                    now,
                    0.,
                    Duration::from_secs(60),
                    Duration::from_secs(120)
                )
                .await
                .unwrap(),
                ScanAdmission::Deferred {
                    until: 220.,
                    retry_after: 0.
                }
            ));
        }
        let recovered = claim(&replica, 220.).await;
        assert_eq!(
            recovered.fail(&replica, "unavailable", 0.).await.unwrap(),
            0.
        );
        let _later = claim(&repo, 280.).await;
        cleanup.finish().await;
    }

    #[test]
    fn snapshot_roundtrip_rejects_unknown_version() {
        let snapshot = SyncHealthSnapshot::empty();
        let value = snapshot.to_value();
        let mut legacy = value.clone();
        legacy.as_object_mut().unwrap().remove("next_scan_at");
        assert_eq!(SyncHealthSnapshot::read(&legacy), Some(snapshot.clone()));
        assert_eq!(SyncHealthSnapshot::read(&value), Some(snapshot));
        assert!(SyncHealthSnapshot::read(&json!({"schema_version":2})).is_none());
        assert!(SyncHealthSnapshot::read(&json!({})).is_none());
    }
}
