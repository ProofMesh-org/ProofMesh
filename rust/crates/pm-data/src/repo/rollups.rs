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
use std::collections::BTreeMap;
use std::sync::Arc;

const INVALID: &str = "invalid or overlapping contribution rollup approvals";
const SCOPE: &str = include_str!("rollup_scope.sql");

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    legacy_member: String,
    github_id: i64,
    /// Only an explicit, independently reviewed legacy token record may
    /// bridge different names. Omission retains the original login check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_token_target: Option<String>,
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
    fn target(&self) -> String {
        self.legacy_token_target
            .clone()
            .unwrap_or_else(|| format!("gh-{}", self.github_id))
    }

    fn valid_subject(&self) -> bool {
        let legacy = self.legacy_member.to_ascii_lowercase();
        let target = self.target();
        self.github_id > 0
            && valid_id(&self.legacy_member)
            && valid_id(&self.review_ref)
            && valid_id(&target)
            && !legacy.eq_ignore_ascii_case(&target)
            && !numeric_fallback(&legacy)
            && (!numeric_fallback(&target.to_ascii_lowercase())
                || target == format!("gh-{}", self.github_id))
    }

    fn overlaps(&self, other: &Self) -> bool {
        let (target, previous) = (self.target(), other.target());
        // A source must belong to one approval and can never be a destination.
        if self
            .legacy_member
            .eq_ignore_ascii_case(&other.legacy_member)
            || self.legacy_member.eq_ignore_ascii_case(&previous)
            || other.legacy_member.eq_ignore_ascii_case(&target)
        {
            return true;
        }
        if self.github_id != other.github_id {
            return target.eq_ignore_ascii_case(&previous);
        }
        // One exact destination per UID, one ticket per source, at most one
        // original (same-login) approval. All others require retired tokens.
        target != previous
            || self.review_ref.eq_ignore_ascii_case(&other.review_ref)
            || (self.legacy_token_target.is_none() && other.legacy_token_target.is_none())
    }
}

fn numeric_fallback(member: &str) -> bool {
    member
        .strip_prefix("gh-")
        .is_some_and(|id| id.bytes().all(|c| c.is_ascii_digit()))
}

impl ContributionRollups {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > 8192 {
            return Err(INVALID.into());
        }
        let entries: Vec<Approval> = serde_json::from_str(text).map_err(|_| INVALID)?;
        if entries.len() > 32
            || entries.iter().enumerate().any(|(i, entry)| {
                !entry.valid_subject()
                    || entry.snapshot_sha256.len() != 64
                    || !entry
                        .snapshot_sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    || entries[..i].iter().any(|other| entry.overlaps(other))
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
            .any(|a| a.target().eq_ignore_ascii_case(member))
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
        .bind(
            entries
                .iter()
                .map(|a| a.legacy_token_target.as_deref())
                .collect::<Vec<_>>(),
        )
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
        self.preview_approval(Approval {
            legacy_member: legacy_member.to_owned(),
            github_id,
            legacy_token_target: None,
            review_ref: review_ref.to_owned(),
            snapshot_sha256: String::new(),
        })
        .await
    }

    /// Require a retired legacy token row in addition to operator review.
    /// A member ID is expected, never a bearer or token ID.
    pub async fn preview_legacy_token_rollup(
        &self,
        legacy_member: &str,
        github_id: i64,
        target_member: &str,
        review_ref: &str,
    ) -> Result<Value, DataError> {
        self.preview_approval(Approval {
            legacy_member: legacy_member.to_owned(),
            github_id,
            legacy_token_target: Some(target_member.to_owned()),
            review_ref: review_ref.to_owned(),
            snapshot_sha256: String::new(),
        })
        .await
    }

    async fn preview_approval(&self, mut approval: Approval) -> Result<Value, DataError> {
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
    fn only_independent_sources_can_share_a_destination() {
        let approval = |name: &str, uid: i64, target: &str, ticket: &str| {
            json!({"legacy_member":name,"github_id":uid,"legacy_token_target":target,
                   "review_ref":ticket,"snapshot_sha256":"d".repeat(64)})
        };
        let first = approval("Past", 42, "Ada", "OPS-1");
        let next = approval("Earlier", 42, "Ada", "OPS-2");
        let parse = |b: Value| ContributionRollups::parse(&json!([first, b]).to_string());
        let valid = parse(next).unwrap();
        assert!(valid.contains_target("ADA"));
        assert!(valid.contains_source("EARLIER"));
        for bad in [
            approval("Earlier", 42, "Ada", "ops-1"),
            approval("Earlier", 42, "Bob", "OPS-2"),
            approval("Earlier", 43, "aDa", "OPS-2"),
            approval("Earlier", 43, "gh-44", "OPS-2"),
            approval("Earlier", 43, "past", "OPS-2"),
            approval("aDa", 43, "Bob", "OPS-2"),
            approval("Past", 43, "Bob", "OPS-2"),
            approval("Self", 43, "self", "OPS-2"),
        ] {
            assert!(parse(bad).is_err());
        }
    }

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
