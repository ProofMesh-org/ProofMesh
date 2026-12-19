//! Cache a fully reconciled gateway scan and its independent progress atomically.
use super::Checkpoint;
use crate::{DataError, PgPoolHandle};
use pm_domain::{
    gateway_catalogue::{merge, CatalogueItem, DeskSnapshot, MergedCatalogue},
    goldbach_gap::{public_gap, PublicGap},
    goldbach_sync::{Detail, ExternalState, Source, Tier, Update},
    GoldbachCatalogue,
};
use serde_json::{json, Value};
use sqlx::PgConnection;
use std::collections::BTreeMap;

const SETTING: &str = "goldbach_gateway_catalogue";

/// Pin both versions before fetching the desks, without holding a connection.
pub struct Snapshot<'a> {
    pool: &'a PgPoolHandle,
    checkpoint: Checkpoint,
    version: i64,
    document: Value,
    at: f64,
}

pub struct Plan<'a> {
    snapshot: Snapshot<'a>,
    merged: MergedCatalogue,
}

/// One decision for every candidate. Pending or failed checks must abort the
/// scan. Excluded means a deliberate decision to omit the entry from the cache.
pub enum Resolution {
    Excluded,
    /// The caller verified the contract and resolved the Host pause policy.
    /// Supply the final gap, including reconciled claim status and depth.
    Confirmed {
        root: String,
        gap: Value,
        inactive: bool,
        claims_only_pause: bool,
    },
}

fn invalid() -> DataError {
    DataError::Conflict("incomplete or inconsistent gateway reconciliation".into())
}

// Do not fall through to public when the configured schema lacks the table.
async fn isolate(db: &mut PgConnection) -> Result<(), DataError> {
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
    )
    .execute(db)
    .await?;
    Ok(())
}

impl<'a> Snapshot<'a> {
    pub async fn load(pool: &'a PgPoolHandle, at: f64) -> Result<Self, DataError> {
        let mut tx = pool.begin_read_only().await?;
        isolate(&mut tx).await?;
        let checkpoint = Checkpoint::load(&mut tx, Source::Gateway).await?;
        let progress = checkpoint.progress();
        if !at.is_finite() || at < progress.retry_after || at < progress.last_full_sync_at {
            return Err(DataError::Conflict("gateway scan deferred or stale".into()));
        }
        let row: Option<(String, i64)> =
            sqlx::query_as("SELECT value,version FROM runtime_settings WHERE name=$1")
                .bind(SETTING)
                .fetch_optional(&mut *tx)
                .await?;
        tx.commit().await?;
        let (raw, version) = row.unwrap_or_else(|| {
            (
                r#"{"catalogue":null,"first_seen":{},"public_details":{}}"#.into(),
                0,
            )
        });
        let malformed = || DataError::Decode("invalid gateway catalogue document".into());
        let document: Value = serde_json::from_str(&raw).map_err(|_| malformed())?;
        if !document.is_object()
            || document
                .get("schema_version")
                .is_some_and(|v| v.as_u64() != Some(1))
            || !(document["catalogue"].is_null() || document["catalogue"].is_object())
            || ["first_seen", "public_details"]
                .iter()
                .any(|key| document.get(*key).is_some_and(|v| !v.is_object()))
        {
            return Err(malformed());
        }
        Ok(Self {
            pool,
            checkpoint,
            version,
            document,
            at,
        })
    }

    pub fn version(&self) -> i64 {
        self.version
    }

    pub fn document(&self) -> &Value {
        &self.document
    }

    pub fn plan(
        self,
        desks: &[DeskSnapshot<'_>],
        existing: &GoldbachCatalogue,
    ) -> Result<Plan<'a>, DataError> {
        if desks.is_empty() {
            return Err(invalid());
        }
        let merged = merge(desks, existing, &self.document, self.at)
            .map_err(|e| DataError::Conflict(e.to_string()))?;
        Ok(Plan {
            snapshot: self,
            merged,
        })
    }

    /// A rate limit changes only Gateway backoff.
    pub async fn defer(self, until: f64) -> Result<Checkpoint, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        isolate(&mut tx).await?;
        self.checkpoint
            .commit(tx, Update::RateLimited { until })
            .await
    }
}

impl Plan<'_> {
    pub fn items(&self) -> &BTreeMap<String, CatalogueItem> {
        &self.merged.items
    }

    pub async fn defer(self, until: f64) -> Result<Checkpoint, DataError> {
        self.snapshot.defer(until).await
    }

    /// Each merged ID must be accounted for exactly once. Unvisited desks and
    /// historical conflict markers remain in the cache supplied by the merge.
    pub async fn apply(
        mut self,
        decisions: Vec<(String, Resolution)>,
    ) -> Result<Checkpoint, DataError> {
        let MergedCatalogue {
            mut items,
            first_seen,
            mut retained,
        } = self.merged;
        let mut checks = BTreeMap::new();
        for (id, decision) in decisions {
            let item = items.remove(&id).ok_or_else(invalid)?;
            let Resolution::Confirmed {
                root,
                mut gap,
                inactive,
                claims_only_pause,
            } = decision
            else {
                retained.remove(&id);
                continue;
            };
            let detail = Detail::parse(&id, &gap).ok_or_else(invalid)?;
            gap["module"] = json!(detail.module);
            let contract = frozen_contract(&gap)?;
            if let Some(registered) = item
                .registered
                .as_ref()
                .filter(|r| r["statement"].as_str().is_some_and(|s| !s.is_empty()))
            {
                if frozen_contract(registered)? != contract {
                    return Err(invalid());
                }
            }
            if let Some(depth) = item.metadata.get("depth") {
                gap["depth"] = depth.clone();
            }
            if !gap["depth"].is_null() && gap["depth"].as_u64().is_none() {
                return Err(invalid());
            }
            if item.metadata["claims_closed"] == true {
                gap["claims_closed"] = json!(true);
            }
            if item.metadata["grace_period"] == true || detail.state == ExternalState::Grace {
                gap["grace_period"] = json!(true);
            }
            let generated = item.metadata["generated"] == true || gap["generated"] == true;
            let closed = |state| !matches!(state, ExternalState::Open | ExternalState::Unknown);
            let published = ExternalState::parse(&item.metadata).ok_or_else(invalid)?;
            if root.is_empty()
                || (!inactive
                    && (!item.listed
                        || claims_only_pause
                        || (published == ExternalState::Unknown
                            && detail.state == ExternalState::Unknown)
                        || closed(published)
                        || closed(detail.state)))
                || (generated && gap["depth"].as_u64().is_none_or(|depth| depth < 2))
            {
                return Err(invalid());
            }
            project_cached_gap(&mut gap, inactive, published)?;
            let revision = match &item.metadata["statement_sha256"] {
                Value::Null => None,
                Value::String(s) if s.trim().is_empty() => None,
                Value::String(s) => Some(s.as_str()),
                _ => return Err(invalid()),
            };
            // Only the filtered gap enters the same CAS as the catalogue.
            if let Some(revision) = revision {
                self.snapshot.document["public_details"][id.as_str()] = json!({
                    "gap": gap, "revision": revision, "catalogue_revision": item.revision,
                });
            }
            let entry = json!({
                "problem":item.problem,"root":root,"inactive":inactive,"gap":gap,
                "catalogue_revision":item.revision,"revision":revision,
                "first_seen_at":item.first_seen_at,"points":item.points,
                "readiness":item.readiness,"generated":generated,
                "claims_only_pause":claims_only_pause,
            });
            checks.insert(id.clone(), (root, contract));
            retained.insert(id, entry);
        }
        if !items.is_empty() {
            return Err(invalid());
        }

        let Snapshot {
            pool,
            checkpoint,
            version,
            mut document,
            at,
        } = self.snapshot;
        document["catalogue"] = Value::Object(retained);
        document["first_seen"] = Value::Object(first_seen);
        if document.get("public_details").is_none() {
            document["public_details"] = json!({});
        }
        let payload = document.to_string();
        let mut tx = pool.begin_read_write().await?;
        isolate(&mut tx).await?;
        check_host(&mut tx, checks).await?;
        let changed = if version == 0 {
            sqlx::query(
                "INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)
                 ON CONFLICT(name) DO NOTHING",
            )
            .bind(SETTING)
            .bind(payload)
            .execute(&mut *tx)
            .await?
        } else {
            sqlx::query(
                "UPDATE runtime_settings SET value=$2,version=version+1
                 WHERE name=$1 AND version=$3",
            )
            .bind(SETTING)
            .bind(payload)
            .bind(version)
            .execute(&mut *tx)
            .await?
        };
        if changed.rows_affected() != 1 {
            return Err(DataError::Conflict("gateway catalogue changed".into()));
        }
        // A stale Gateway cursor rolls back even a successful cache write.
        checkpoint
            .commit(
                tx,
                Update::Finished {
                    tier: Tier::Full,
                    at,
                    checked: 0,
                    grace_pauses: 0,
                    retirements: 0,
                },
            )
            .await
    }
}

pub(crate) fn frozen_contract(gap: &Value) -> Result<PublicGap, DataError> {
    // Only comment-free contracts can currently be reproduced here.
    let mut contract = public_gap(gap).map_err(|_| invalid())?;
    let file = format!("lean/{}.lean", contract.module_name.replace('.', "/"));
    if gap["file"] != file || gap.get("shared_prelude").is_some_and(|p| p != "") {
        return Err(invalid());
    }
    if let Err(index) = contract
        .imports
        .binary_search_by(|s| s.as_str().cmp("Mathlib"))
    {
        contract.imports.insert(index, "Mathlib".into());
    }
    Ok(contract)
}

// Confirm the frozen Host identity in one query and hold it until commit.
pub(crate) async fn check_host(
    db: &mut PgConnection,
    mut checks: BTreeMap<String, (String, PublicGap)>,
) -> Result<(), DataError> {
    if checks.is_empty() {
        return Ok(());
    }
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT t.task_id,n.node_id,t.module_name,t.frozen_statement,t.imports
                 FROM tasks t JOIN nodes n USING(task_id)
                 WHERE t.backend='lean' AND t.shared_prelude='' AND t.task_id=ANY($1::text[]) AND n.parent_node_id IS NULL
                 ORDER BY t.task_id,n.node_id FOR SHARE OF t,n",
    )
    .bind(checks.keys().collect::<Vec<_>>())
    .fetch_all(db)
    .await?;
    for (id, root, module, statement, raw) in rows {
        let (expected_root, contract) = checks.remove(&id).ok_or_else(invalid)?;
        let imports: Vec<String> = serde_json::from_str(&raw).map_err(|_| invalid())?;
        if root != expected_root
            || module != contract.module_name
            || statement != contract.frozen_statement
            || (imports != contract.imports
                && !imports
                    .iter()
                    .eq(contract.imports.iter().filter(|name| *name != "Mathlib")))
        {
            return Err(invalid());
        }
    }
    if !checks.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

fn project_cached_gap(
    gap: &mut Value,
    inactive: bool,
    published: ExternalState,
) -> Result<(), DataError> {
    // Do not store raw discovery rows or arbitrary public detail fields.
    gap.as_object_mut().ok_or_else(invalid)?.retain(|k, _| {
        matches!(
            k.as_str(),
            "id" | "module"
                | "file"
                | "imports"
                | "statement"
                | "proved"
                | "resolved"
                | "refutation"
                | "status"
                | "answer_review"
                | "claims_closed"
                | "depth"
                | "grace_period"
        )
    });

    let empty_status = gap
        .get("status")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty());
    if !inactive
        && published == ExternalState::Open
        && empty_status
        && ExternalState::parse(gap) == Some(ExternalState::Unknown)
    {
        gap["proved"] = json!(false);
    }
    Ok(())
}

#[test]
fn cache_only_infers_open_from_affirmative_publication() {
    use ExternalState::*;
    for (mut gap, inactive, published, expected) in [
        (json!({"proved":false}), false, Unknown, Open),
        (json!({"status":"open"}), false, Unknown, Open),
        (json!({}), false, Open, Open),
        (json!({}), false, Unknown, Unknown),
        (json!({}), true, Open, Unknown),
        (json!({"proved":true}), true, Open, Solved),
        (
            json!({"proved":false,"refutation":true}),
            true,
            Solved,
            Solved,
        ),
        (
            json!({"proved":false,"resolved":true}),
            true,
            Solved,
            Solved,
        ),
        (json!({"resolved":true}), true, Solved, Solved),
        (json!({"status":"closed"}), true, Solved, Solved),
    ] {
        project_cached_gap(&mut gap, inactive, published).unwrap();
        assert_eq!(ExternalState::parse(&gap), Some(expected));
    }
}
