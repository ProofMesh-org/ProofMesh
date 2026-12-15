//! #507 S1: internal score ledger foundation.
//! Append-only events with a source distinction (floor / problem_pass / report /
//! reversal); rollback is a reversal entry, never a delete. Writes are gated by
//! the `internal_score_ledger` runtime_settings switch and stay off by default.

use crate::DataError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SWITCH_KEY: &str = "internal_score_ledger";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreEventSource {
    Floor,
    ProblemPass,
    Report,
    Reversal,
}

impl ScoreEventSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Floor => "floor",
            Self::ProblemPass => "problem_pass",
            Self::Report => "report",
            Self::Reversal => "reversal",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScoreEventInput {
    pub source: ScoreEventSource,
    pub member_id: String,
    pub subject: String,
    pub points: f64,
    pub ratio_snapshot: Option<f64>,
    pub reversal_of: Option<String>,
    pub idempotency_key: Option<String>,
    pub created_at: f64,
}

/// Result of a reversal append attempt. Distinguishes the three states that
/// previously all collapsed into a bare unit `Ok`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendOutcome {
    /// A reversal event was appended.
    Appended,
    /// A reversal for the original event already exists (idempotent replay).
    AlreadyReversed,
    /// The ledger switch is off; nothing was written.
    Disabled,
}

/// Parse the ledger switch document; anything missing or malformed stays off.
pub fn parse_score_ledger_switch(value: &str) -> bool {
    serde_json::from_str::<Value>(value)
        .ok()
        .and_then(|doc| doc.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

#[async_trait]
pub trait ScoreLedgerRepository: Send + Sync {
    async fn score_ledger_enabled(&self) -> Result<bool, DataError>;
    async fn append_score_event(&self, event: &ScoreEventInput) -> Result<(), DataError>;
    async fn append_score_reversal(
        &self,
        original_event_id: &str,
        member_id: &str,
        reason: &str,
        now: f64,
    ) -> Result<AppendOutcome, DataError>;
    async fn score_balance(&self, member_id: &str, as_of: f64) -> Result<f64, DataError>;
}

#[async_trait]
impl ScoreLedgerRepository for crate::repo::PgRepositories {
    async fn score_ledger_enabled(&self) -> Result<bool, DataError> {
        let row: Option<String> =
            sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
                .bind(SWITCH_KEY)
                .fetch_optional(self.pool.pool())
                .await?;
        Ok(row
            .as_deref()
            .map(parse_score_ledger_switch)
            .unwrap_or(false))
    }

    async fn append_score_event(&self, event: &ScoreEventInput) -> Result<(), DataError> {
        if !event.created_at.is_finite() || event.created_at < 0. {
            return Err(DataError::Query("invalid ledger time".into()));
        }
        if !event.points.is_finite() {
            return Err(DataError::Query("invalid ledger points".into()));
        }
        if !self.score_ledger_enabled().await? {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO internal_score_events
                (event_id, source, member_id, subject, points, ratio_snapshot,
                 reversal_of, idempotency_key, created_at)
             VALUES (gen_random_uuid()::text, $1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (idempotency_key) DO NOTHING",
        )
        .bind(event.source.as_str())
        .bind(&event.member_id)
        .bind(&event.subject)
        .bind(event.points)
        .bind(event.ratio_snapshot)
        .bind(&event.reversal_of)
        .bind(&event.idempotency_key)
        .bind(event.created_at)
        .execute(self.pool.pool())
        .await?;
        Ok(())
    }

    async fn append_score_reversal(
        &self,
        original_event_id: &str,
        member_id: &str,
        reason: &str,
        now: f64,
    ) -> Result<AppendOutcome, DataError> {
        if !self.score_ledger_enabled().await? {
            return Ok(AppendOutcome::Disabled);
        }
        let original: Option<(f64, String)> =
            sqlx::query_as("SELECT points, member_id FROM internal_score_events WHERE event_id=$1")
                .bind(original_event_id)
                .fetch_optional(self.pool.pool())
                .await?;
        let Some((points, original_member)) = original else {
            return Err(DataError::NotFound(format!(
                "score event {original_event_id:?} not found"
            )));
        };
        if original_member != member_id {
            return Err(DataError::Query(format!(
                "reversal member {member_id:?} does not match original event member {original_member:?}"
            )));
        }
        let reversal_key = format!("reversal:{original_event_id}");
        let existing: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM internal_score_events WHERE idempotency_key=$1",
        )
        .bind(&reversal_key)
        .fetch_one(self.pool.pool())
        .await?;
        if existing > 0 {
            return Ok(AppendOutcome::AlreadyReversed);
        }
        self.append_score_event(&ScoreEventInput {
            source: ScoreEventSource::Reversal,
            member_id: member_id.into(),
            subject: reason.into(),
            points: -points,
            ratio_snapshot: None,
            reversal_of: Some(original_event_id.into()),
            idempotency_key: Some(reversal_key),
            created_at: now,
        })
        .await?;
        // Concurrent reversals may both pass the pre-check; the ledger's
        // idempotency key keeps the second append a no-op, so the stored
        // state stays correct even though both report Appended.
        Ok(AppendOutcome::Appended)
    }

    async fn score_balance(&self, member_id: &str, as_of: f64) -> Result<f64, DataError> {
        let balance: f64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(points), 0) FROM internal_score_events
             WHERE member_id=$1 AND created_at<=$2",
        )
        .bind(member_id)
        .bind(as_of)
        .fetch_one(self.pool.pool())
        .await?;
        Ok(balance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_parsing_stays_off_by_default() {
        assert!(!parse_score_ledger_switch(""));
        assert!(!parse_score_ledger_switch("not json"));
        assert!(!parse_score_ledger_switch("{}"));
        assert!(!parse_score_ledger_switch(r#"{"enabled":false}"#));
        assert!(parse_score_ledger_switch(r#"{"enabled":true}"#));
    }

    #[test]
    fn sources_round_trip_their_sql_labels() {
        assert_eq!(ScoreEventSource::Floor.as_str(), "floor");
        assert_eq!(ScoreEventSource::ProblemPass.as_str(), "problem_pass");
        assert_eq!(ScoreEventSource::Report.as_str(), "report");
        assert_eq!(ScoreEventSource::Reversal.as_str(), "reversal");
        let json = serde_json::to_string(&ScoreEventSource::ProblemPass).unwrap();
        assert_eq!(json, "\"problem_pass\"");
    }
}
