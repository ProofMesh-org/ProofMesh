use super::*;
use sqlx::{postgres::PgRow, Row};
use std::future::poll_fn;

#[derive(Default)]
pub(super) struct History {
    pub inputs: ContributionInputs,
    pub usage: LiveUsage,
    pub active_seconds: f64,
    pub recent: Vec<RecentCompletionRecord>,
}

const SESSIONS: &str = "
SELECT task_id, node_id, node_version, member_key, model_id, harness, active_seconds,
       verify_calls, compile_ms, saved_checkpoint, reported_input_tokens::text,
       reported_output_tokens::text, reported_total_tokens::text, outcome,
       CASE WHEN $1 AND outcome IN ('VERIFIED','DECOMPOSED') THEN ended_at END AS ended_at
FROM contribution_sessions ORDER BY session_id";

pub(super) async fn load(
    db: &mut PgConnection,
    cache: &live_cache::LiveCache,
    dashboard: bool,
) -> Result<History, DataError> {
    let mut history = History::default();
    history.inputs.nodes = cache.nodes(db).await?;
    let mut recent = Vec::new();
    // Decode and fold as rows arrive. Keep only the scoring inputs, not a
    // second copy of the entire history in PgRows. Re-read old sessions too:
    // corrections, reopenings and deletions need not advance any watermark.
    let mut rows = sqlx::query(SESSIONS).bind(dashboard).fetch(db);
    while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
        let row = row?;
        let session = ContributionSession::decode(&row)?;
        let seconds = history.active_seconds + session.active_seconds;
        // Match PostgreSQL SUM(float8) on overflow of finite inputs.
        if seconds.is_infinite()
            && history.active_seconds.is_finite()
            && session.active_seconds.is_finite()
        {
            return Err(DataError::Query("query failed".into()));
        }
        history.active_seconds = seconds;
        if dashboard {
            add_usage(&mut history.usage, &session)?;
            if matches!(session.outcome.as_str(), "VERIFIED" | "DECOMPOSED") {
                record_completion(
                    &mut recent,
                    row.try_get("ended_at")?,
                    history.inputs.sessions.len(),
                );
            }
        }
        history.inputs.sessions.push(session);
    }
    for (ended_at, index) in recent {
        let s = &history.inputs.sessions[index];
        history.recent.push(RecentCompletionRecord {
            node_id: s.node_id.clone(),
            task_id: s.task_id.clone(),
            member_key: s.member_key.clone(),
            model_id: s.model_id.clone(),
            harness: s.harness.clone(),
            outcome: s.outcome.clone(),
            ended_at,
            active_seconds: s.active_seconds,
            reported_total_tokens: s.reported_total_tokens,
        });
    }
    Ok(history)
}

fn add_usage(usage: &mut LiveUsage, session: &ContributionSession) -> Result<(), DataError> {
    for (sum, value, name) in [
        (
            &mut usage.proof_tokens,
            session.reported_total_tokens,
            "proof",
        ),
        (
            &mut usage.input_tokens,
            session.reported_input_tokens,
            "input",
        ),
        (
            &mut usage.output_tokens,
            session.reported_output_tokens,
            "output",
        ),
    ] {
        *sum = sum
            .checked_add(value)
            .ok_or_else(|| DataError::Decode(format!("invalid token count in {name}")))?;
    }
    Ok(())
}

// PostgreSQL ORDER BY ended_at DESC, session_id DESC sorts NULL before NaN
// before numbers. Equal times (including signed zero) favor the incoming row
// because SESSIONS visits IDs in ascending order. Only clone the ten winners.
fn record_completion(recent: &mut Vec<(Option<f64>, usize)>, at: Option<f64>, index: usize) {
    let position = recent.partition_point(|&(old, _)| match (old, at) {
        (None, Some(_)) => true,
        (Some(a), Some(b)) => a > b || (a.is_nan() && !b.is_nan()),
        _ => false,
    });
    if position < 10 {
        recent.insert(position, (at, index));
        recent.truncate(10);
    }
}

impl DecodeRow for ContributionNode {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            node_id: row.try_get("node_id")?,
            parent_node_id: row.try_get("parent_node_id")?,
            version: row.try_get("version")?,
            status: row.try_get("status")?,
            difficulty: row.try_get("difficulty")?,
            contributor: row.try_get("contributor")?,
            model_id: row.try_get("model_id")?,
            harness: row.try_get("harness")?,
            statement: row.try_get("statement")?,
            ..Default::default()
        })
    }
}
impl DecodeRow for ContributionSession {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            task_id: row.try_get("task_id")?,
            node_id: row.try_get("node_id")?,
            node_version: row.try_get("node_version")?,
            member_key: row.try_get("member_key")?,
            model_id: row.try_get("model_id")?,
            harness: row.try_get("harness")?,
            active_seconds: row.try_get("active_seconds")?,
            verify_calls: row.try_get("verify_calls")?,
            compile_ms: row.try_get("compile_ms")?,
            saved_checkpoint: row.try_get::<i32, _>("saved_checkpoint")? != 0,
            reported_input_tokens: rows::token_count(row, "reported_input_tokens")?,
            reported_output_tokens: rows::token_count(row, "reported_output_tokens")?,
            reported_total_tokens: rows::token_count(row, "reported_total_tokens")?,
            outcome: row.try_get("outcome")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_order_honors_postgres_nulls_nan_and_equal_timestamps() {
        let times = [
            Some(-9.),
            None,
            Some(f64::NAN),
            Some(1.),
            Some(-0.),
            Some(0.),
            Some(f64::NEG_INFINITY),
            Some(f64::INFINITY),
            None,
            Some(f64::NAN),
            Some(1.),
            Some(-1.),
        ];
        let mut recent = Vec::new();
        for (index, time) in times.into_iter().enumerate() {
            record_completion(&mut recent, time, index);
        }
        let ids: Vec<_> = recent.into_iter().map(|(_, i)| i).collect();
        assert_eq!(ids, [8, 1, 9, 2, 7, 10, 3, 5, 4, 11]);
    }

    #[test]
    fn usage_checks_all_three_wide_totals_independently() {
        let mut usage = LiveUsage::default();
        let session = ContributionSession {
            reported_input_tokens: u128::MAX,
            reported_output_tokens: u128::MAX,
            reported_total_tokens: u128::MAX,
            ..Default::default()
        };
        add_usage(&mut usage, &session).unwrap();
        for (total, input, output) in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
            let extra = ContributionSession {
                reported_total_tokens: total,
                reported_input_tokens: input,
                reported_output_tokens: output,
                ..Default::default()
            };
            assert!(matches!(
                add_usage(&mut usage, &extra),
                Err(DataError::Decode(_))
            ));
        }
    }
}
