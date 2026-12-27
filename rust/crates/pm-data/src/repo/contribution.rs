use super::*;
use sqlx::{postgres::PgRow, Row};

#[derive(Default)]
pub(super) struct History {
    pub inputs: ContributionInputs,
    pub usage: LiveUsage,
    pub active_seconds: f64,
    pub recent: Vec<RecentCompletionRecord>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    cache: &live_cache::LiveCache,
    dashboard: bool,
    include_raw_sessions: bool,
) -> Result<History, DataError> {
    let nodes = cache.nodes(db).await?;
    let loaded = cache.sessions(db, dashboard, include_raw_sessions).await?;
    Ok(History {
        inputs: ContributionInputs {
            nodes,
            sessions: loaded.sessions,
            events: Vec::new(),
            session_rollup: loaded.session_rollup,
        },
        usage: loaded.usage,
        active_seconds: loaded.active_seconds,
        recent: loaded.recent,
    })
}

#[cfg(test)]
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
// because sessions are visited in ascending session_id order. Only keep the ten winners.
pub(super) fn record_completion(
    recent: &mut Vec<(Option<f64>, usize)>,
    at: Option<f64>,
    index: usize,
) {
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
