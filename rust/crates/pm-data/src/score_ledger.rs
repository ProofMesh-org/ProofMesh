//! #507 S1: internal score ledger foundation.
//! Append-only events with a source distinction (floor / problem_pass / report /
//! reversal); rollback is a reversal entry, never a delete. Writes are gated by
//! the `internal_score_ledger` runtime_settings switch and stay off by default.
//! The append-only guard, reversal negation and idempotency key are enforced in
//! the schema itself (migration 0012), not only by this module.

use crate::DataError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SWITCH_KEY: &str = "internal_score_ledger";

/// `(source, member_id, subject, points, ratio_snapshot, reversal_of)` read
/// back to compare an idempotent replay against the stored immutable fields.
type StoredEventRow = (String, String, String, f64, Option<f64>, Option<String>);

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

/// Outcome of one ledger append attempt. Distinguishes the disabled switch,
/// a fresh insert, an identical replay, a conflicting replay (same key with
/// different immutable fields) and an already-recorded reversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendOutcome {
    /// A new row was inserted.
    Appended,
    /// The idempotency key already exists with identical immutable fields.
    Replayed,
    /// The idempotency key already exists with different immutable fields.
    Conflict,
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
    /// Appends one non-reversal event. Requires a non-empty idempotency key
    /// (stable business key); identical replay returns `Replayed`, a reused
    /// key with different immutable fields returns `Conflict`.
    async fn append_score_event(&self, event: &ScoreEventInput)
        -> Result<AppendOutcome, DataError>;
    /// Appends the single reversal of an original event (member and negated
    /// amount are derived from the original; the schema re-checks them).
    async fn append_score_reversal(
        &self,
        original_event_id: &str,
        member_id: &str,
        reason: &str,
        now: f64,
    ) -> Result<AppendOutcome, DataError>;
    async fn score_balance(&self, member_id: &str, as_of: f64) -> Result<f64, DataError>;
}

fn validate_event(event: &ScoreEventInput, allow_reversal: bool) -> Result<(), DataError> {
    if !event.created_at.is_finite() || event.created_at < 0. {
        return Err(DataError::Query("invalid ledger time".into()));
    }
    if !event.points.is_finite() {
        return Err(DataError::Query("invalid ledger points".into()));
    }
    if event.member_id.trim().is_empty() {
        return Err(DataError::Query("score event requires a member".into()));
    }
    if let Some(ratio) = event.ratio_snapshot {
        if !ratio.is_finite() || !(0. ..=1.).contains(&ratio) {
            return Err(DataError::Query(
                "ratio snapshot must be a finite value in [0, 1]".into(),
            ));
        }
    }
    let key = match event.idempotency_key.as_deref() {
        Some(key) if !key.trim().is_empty() && key.len() <= 512 => key,
        _ => {
            return Err(DataError::Query(
                "score events require a non-empty idempotency key".into(),
            ))
        }
    };
    let _ = key;
    match (event.source, &event.reversal_of) {
        (ScoreEventSource::Reversal, Some(_)) if allow_reversal => {
            if event.points > 0. {
                return Err(DataError::Query(
                    "a reversal must not carry a positive amount".into(),
                ));
            }
        }
        (ScoreEventSource::Reversal, _) => {
            return Err(DataError::Query(
                "reversal events are constructed only by append_score_reversal".into(),
            ))
        }
        (_, Some(_)) => {
            return Err(DataError::Query(
                "only a reversal event may carry reversal_of".into(),
            ))
        }
        (_, None) => {
            if event.points < 0. {
                return Err(DataError::Query(
                    "non-reversal score events must not carry a negative amount".into(),
                ));
            }
        }
    }
    Ok(())
}

async fn insert_event(
    pool: &sqlx::PgPool,
    event: &ScoreEventInput,
    allow_reversal: bool,
) -> Result<AppendOutcome, DataError> {
    validate_event(event, allow_reversal)?;
    let res = sqlx::query(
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
    .execute(pool)
    .await?;
    if res.rows_affected() == 1 {
        return Ok(AppendOutcome::Appended);
    }
    let key = event.idempotency_key.as_deref().unwrap_or_default();
    let stored: Option<StoredEventRow> = sqlx::query_as(
        "SELECT source, member_id, subject, points, ratio_snapshot, reversal_of
         FROM internal_score_events WHERE idempotency_key=$1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let Some((source, member_id, subject, points, ratio_snapshot, reversal_of)) = stored else {
        return Err(DataError::Query(
            "idempotency conflict on an event that could not be read back".into(),
        ));
    };
    let same = source == event.source.as_str()
        && member_id == event.member_id
        && subject == event.subject
        && points == event.points
        && ratio_snapshot == event.ratio_snapshot
        && reversal_of == event.reversal_of;
    Ok(if same {
        AppendOutcome::Replayed
    } else {
        AppendOutcome::Conflict
    })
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

    async fn append_score_event(
        &self,
        event: &ScoreEventInput,
    ) -> Result<AppendOutcome, DataError> {
        validate_event(event, false)?;
        if !self.score_ledger_enabled().await? {
            return Ok(AppendOutcome::Disabled);
        }
        insert_event(self.pool.pool(), event, false).await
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
        let original: Option<(f64, String, String)> = sqlx::query_as(
            "SELECT points, member_id, source FROM internal_score_events WHERE event_id=$1",
        )
        .bind(original_event_id)
        .fetch_optional(self.pool.pool())
        .await?;
        let Some((points, original_member, original_source)) = original else {
            return Err(DataError::NotFound(format!(
                "score event {original_event_id:?} not found"
            )));
        };
        if original_source == ScoreEventSource::Reversal.as_str() {
            return Err(DataError::Query(
                "a reversal event cannot itself be reversed".into(),
            ));
        }
        if original_member != member_id {
            return Err(DataError::Query(format!(
                "reversal member {member_id:?} does not match original event member {original_member:?}"
            )));
        }
        let event = ScoreEventInput {
            source: ScoreEventSource::Reversal,
            member_id: member_id.into(),
            subject: reason.into(),
            points: -points,
            ratio_snapshot: None,
            reversal_of: Some(original_event_id.into()),
            idempotency_key: Some(format!("reversal:{original_event_id}")),
            created_at: now,
        };
        match insert_event(self.pool.pool(), &event, true).await? {
            AppendOutcome::Appended => Ok(AppendOutcome::Appended),
            AppendOutcome::Replayed => Ok(AppendOutcome::AlreadyReversed),
            other => Ok(other),
        }
    }

    async fn score_balance(&self, member_id: &str, as_of: f64) -> Result<f64, DataError> {
        // PostgreSQL orders NaN above +Infinity, so an unvalidated NaN would
        // silently return the member's all-time balance (review: validate as_of).
        if !as_of.is_finite() || as_of < 0. {
            return Err(DataError::Query("invalid score balance as_of time".into()));
        }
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

/// Mirror the main site's 保底分 (floor) into the internal ledger.
///
/// The points-service projection keeps per-UID receipts in
/// `runtime_settings[name='goldbach_points:user:<uid>']`; its `heartbeat`
/// counter is the number of credited heartbeat hours, each worth one floor
/// point (`HEARTBEAT_BONUS_POINTS = 1` on the main site). This function
/// ensures exactly N floor events exist for that UID: one event per credited
/// hour, keyed `floor:heartbeat:<uid>:<hour>` so repeated runs are idempotent
/// and a counter that only grows adds only the missing hours. Goes through
/// [`ScoreLedgerRepository::append_score_event`], so it respects the
/// `internal_score_ledger` switch (off => nothing written).
pub async fn ingest_floor_credits(
    pool: &crate::PgPoolHandle,
    now: f64,
) -> Result<usize, DataError> {
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid floor ingest time".into()));
    }
    let repo = crate::repo::PgRepositories::new(pool.clone());
    if !repo.score_ledger_enabled().await? {
        return Ok(0);
    }
    // A malformed or enormous counter must not spin billions of writes: cap
    // the newly credited hours per call and refuse absurd values.
    const MAX_FLOOR_HOURS: u64 = 100_000;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, value FROM runtime_settings
         WHERE starts_with(name, 'goldbach_points:user:')",
    )
    .fetch_all(pool.pool())
    .await?;
    let mut appended = 0usize;
    for (name, raw) in rows {
        let Some(uid) = name
            .strip_prefix("goldbach_points:user:")
            .and_then(|suffix| suffix.parse::<i64>().ok())
        else {
            continue;
        };
        if uid <= 0 {
            continue;
        }
        let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let hours = doc
            .get("heartbeat")
            .and_then(Value::as_f64)
            .filter(|hours| hours.is_finite() && *hours >= 0.)
            .map(|hours| {
                // floor() the counter but keep only sane values; a corrupt
                // huge number is clamped instead of looping.
                let floored = hours.floor().max(0.);
                if floored <= u64::MAX as f64 {
                    (floored as u64).min(MAX_FLOOR_HOURS)
                } else {
                    MAX_FLOOR_HOURS
                }
            })
            .unwrap_or(0);
        if hours == 0 {
            continue;
        }
        let member: Option<String> =
            sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id=$1")
                .bind(uid)
                .fetch_optional(pool.pool())
                .await?;
        let Some(member_id) = member else {
            continue;
        };
        let prefix = format!("floor:heartbeat:{uid}:");
        let existing: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM internal_score_events
             WHERE source='floor' AND starts_with(idempotency_key, $1)",
        )
        .bind(&prefix)
        .fetch_one(pool.pool())
        .await?;
        let existing = existing.max(0) as u64;
        for hour in (existing + 1)..=hours {
            let event = ScoreEventInput {
                source: ScoreEventSource::Floor,
                member_id: member_id.clone(),
                subject: format!("goldbach-heartbeat:{uid}"),
                points: 1.0,
                ratio_snapshot: None,
                reversal_of: None,
                idempotency_key: Some(format!("{prefix}{hour}")),
                created_at: now,
            };
            match repo.append_score_event(&event).await? {
                AppendOutcome::Appended => appended += 1,
                AppendOutcome::Disabled => return Ok(appended),
                AppendOutcome::Replayed => {}
                AppendOutcome::Conflict => {
                    return Err(DataError::Conflict(
                        "floor event idempotency conflict".into(),
                    ))
                }
                AppendOutcome::AlreadyReversed => {}
            }
        }
    }
    Ok(appended)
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
        for (source, label) in [
            (ScoreEventSource::Floor, "floor"),
            (ScoreEventSource::ProblemPass, "problem_pass"),
            (ScoreEventSource::Report, "report"),
            (ScoreEventSource::Reversal, "reversal"),
        ] {
            assert_eq!(source.as_str(), label);
        }
    }

    fn event(source: ScoreEventSource, points: f64) -> ScoreEventInput {
        ScoreEventInput {
            source,
            member_id: "Alice".into(),
            subject: "gap-x".into(),
            points,
            ratio_snapshot: None,
            reversal_of: None,
            idempotency_key: Some("k".into()),
            created_at: 1.,
        }
    }

    #[test]
    fn validation_requires_key_and_domains() {
        let mut e = event(ScoreEventSource::Floor, 2.);
        e.idempotency_key = None;
        assert!(validate_event(&e, false).is_err());
        e.idempotency_key = Some(" ".into());
        assert!(validate_event(&e, false).is_err());
        assert!(validate_event(&event(ScoreEventSource::Floor, -1.), false).is_err());
        assert!(validate_event(&event(ScoreEventSource::Floor, f64::NAN), false).is_err());
        let mut ratio = event(ScoreEventSource::ProblemPass, 1.);
        ratio.ratio_snapshot = Some(1.5);
        assert!(validate_event(&ratio, false).is_err());
        let mut direct = event(ScoreEventSource::Reversal, -1.);
        direct.reversal_of = Some("orig".into());
        assert!(validate_event(&direct, false).is_err());
        assert!(validate_event(&direct, true).is_ok());
        let mut stray = event(ScoreEventSource::Floor, 1.);
        stray.reversal_of = Some("orig".into());
        assert!(validate_event(&stray, false).is_err());
    }
}
