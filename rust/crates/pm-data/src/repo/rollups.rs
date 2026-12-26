//! Operator-reviewed, display-only attribution of dormant legacy histories.
//! Never resolve identities through this map for authentication or settlement.
use super::{DataError, PgConnection, PgRepositories};
use pm_domain::{
    canonical_member, contains_proofmesh_secret, validate_member_id, validate_member_roles,
    ContributionInputs,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const INVALID: &str = "invalid or overlapping contribution rollup approvals";
const SCOPE: &str = include_str!("rollup_scope.sql");

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    legacy_member: String,
    github_id: i64,
    review_ref: String,
    snapshot_sha256: String,
}

#[derive(Clone, Default, PartialEq)]
pub struct ContributionRollups(Arc<[Approval]>);

impl std::fmt::Debug for ContributionRollups {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContributionRollups")
            .field("count", &self.0.len())
            .finish()
    }
}

fn valid_id(id: &str) -> bool {
    validate_member_id(id).is_ok() && id.trim() == id && !contains_proofmesh_secret(id)
}

impl Approval {
    fn valid_subject(&self) -> bool {
        let legacy = self.legacy_member.to_ascii_lowercase();
        self.github_id > 0
            && valid_id(&self.legacy_member)
            && valid_id(&self.review_ref)
            && !legacy
                .strip_prefix("gh-")
                .is_some_and(|id| id.bytes().all(|c| c.is_ascii_digit()))
    }
}

impl ContributionRollups {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > 8192 {
            return Err(INVALID.into());
        }
        let entries: Vec<Approval> = serde_json::from_str(text).map_err(|_| INVALID)?;
        let mut sources = BTreeSet::new();
        let mut targets = BTreeSet::new();
        if entries.len() > 32
            || entries.iter().any(|entry| {
                !entry.valid_subject()
                    || entry.snapshot_sha256.len() != 64
                    || !entry
                        .snapshot_sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    || !sources.insert(entry.legacy_member.to_ascii_lowercase())
                    || !targets.insert(entry.github_id)
            })
        {
            return Err(INVALID.into());
        }
        Ok(Self(entries.into()))
    }

    pub fn contains_source(&self, member: &str) -> bool {
        self.0
            .iter()
            .any(|a| a.legacy_member.eq_ignore_ascii_case(member))
    }

    pub fn contains_target(&self, member: &str) -> bool {
        self.0
            .iter()
            .any(|a| format!("gh-{}", a.github_id).eq_ignore_ascii_case(member))
    }

    pub(super) async fn resolve(
        &self,
        db: &mut PgConnection,
        input: &ContributionInputs,
    ) -> Result<BTreeMap<String, String>, DataError> {
        let mut result = BTreeMap::new();
        if self.0.is_empty() {
            return Ok(result);
        }
        for row in scopes(db, &self.0).await? {
            let source: String = row.try_get("legacy")?;
            let hash: &str = row.try_get("snapshot_sha256")?;
            if self
                .0
                .iter()
                .any(|a| a.legacy_member == source && a.snapshot_sha256 == hash)
                // Live exploration events were retired. Don't silently expand
                // this approval if another source of contributions is added.
                && !input
                    .events
                    .iter()
                    .any(|e| canonical_member(&e.operator) == source)
            {
                result.insert(source, row.try_get("member_id")?);
            }
        }
        Ok(result)
    }
}

async fn scopes(
    db: &mut PgConnection,
    entries: &[Approval],
) -> Result<Vec<sqlx::postgres::PgRow>, DataError> {
    let rows = sqlx::query(SCOPE)
        .bind(entries.iter().map(|a| &a.legacy_member).collect::<Vec<_>>())
        .bind(entries.iter().map(|a| a.github_id).collect::<Vec<_>>())
        .bind(entries.iter().map(|a| &a.review_ref).collect::<Vec<_>>())
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .filter(|row| {
            row.try_get::<&str, _>("roles")
                .ok()
                .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                .is_some_and(|roles| validate_member_roles(&roles, None).is_ok())
        })
        .collect())
}

impl PgRepositories {
    /// Offline operator preview. No HTTP/MCP entrypoint and no persistent writes.
    pub async fn preview_contribution_rollup(
        &self,
        legacy_member: &str,
        github_id: i64,
        review_ref: &str,
    ) -> Result<Value, DataError> {
        let mut approval = Approval {
            legacy_member: legacy_member.to_owned(),
            github_id,
            review_ref: review_ref.to_owned(),
            snapshot_sha256: String::new(),
        };
        if !approval.valid_subject() {
            return Err(DataError::InvalidInput(INVALID.into()));
        }
        let mut tx = self.pool.begin_read_only().await?;
        let rows = scopes(&mut tx, std::slice::from_ref(&approval)).await?;
        tx.commit().await?;
        let row = rows.first().ok_or_else(|| {
            DataError::Conflict(
                "missing or conflicting identities, active source, or empty history".into(),
            )
        })?;
        approval.snapshot_sha256 = row.try_get("snapshot_sha256")?;
        Ok(json!({
            "approval": approval,
            "node_count": row.try_get::<i64,_>("node_count")?,
            "session_count": row.try_get::<i64,_>("session_count")?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_and_redacted() {
        let entry = json!({"legacy_member":"Ada","github_id":42,"review_ref":"OPS-123",
            "snapshot_sha256":"d".repeat(64)});
        let valid = ContributionRollups::parse(&json!([entry]).to_string()).unwrap();
        assert!(valid.contains_source("ADA") && valid.contains_target("GH-42"));
        assert!(!format!("{valid:?}").contains("Ada"));
        for (key, value) in [
            ("legacy_member", json!("Ada:1")),
            ("legacy_member", json!("GH-41")),
            ("github_id", json!(0)),
            ("snapshot_sha256", json!("bad")),
            ("extra", json!(true)),
            ("review_ref", json!(" ")),
        ] {
            let mut bad = entry.clone();
            bad[key] = value;
            assert!(ContributionRollups::parse(&json!([bad]).to_string()).is_err());
        }
        for (name, uid) in [("ada", 43), ("Other", 42)] {
            let bad = json!({"legacy_member":name,"github_id":uid,"review_ref":"OPS-12",
                "snapshot_sha256":"e".repeat(64)});
            assert!(ContributionRollups::parse(&json!([entry, bad]).to_string()).is_err());
        }
    }
}
