//! Both paths add rows in session_id order. Regrouping a SQL SUM(float8)
//! can change the low bits of the dashboard total or of an individual bucket.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default)]
pub(super) struct Metrics {
    pub active_seconds: f64,
    pub verify_calls: i32,
    pub compile_ms: i64,
    pub reported_input_tokens: u128,
    pub reported_output_tokens: u128,
    pub reported_total_tokens: u128,
}

impl Metrics {
    pub(super) fn from_pg(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            active_seconds: row.try_get("active_seconds")?,
            verify_calls: row.try_get("verify_calls")?,
            compile_ms: row.try_get("compile_ms")?,
            reported_input_tokens: rows::token_count(row, "reported_input_tokens")?,
            reported_output_tokens: rows::token_count(row, "reported_output_tokens")?,
            reported_total_tokens: rows::token_count(row, "reported_total_tokens")?,
        })
    }
}

#[derive(Default)]
pub(super) struct Totals {
    count: usize,
    active_seconds: f64,
    seconds_overflow: bool,
    usage: LiveUsage,
    usage_overflow: Option<&'static str>,
    token_overflow: bool,
}

impl Totals {
    pub(super) fn add(&mut self, b: &mut SessionBucketRollup, row: &Metrics) {
        self.count += 1;
        let next = self.active_seconds + row.active_seconds;
        // Match PostgreSQL SUM(float8) on overflow of finite inputs.
        self.seconds_overflow |=
            next.is_infinite() && self.active_seconds.is_finite() && row.active_seconds.is_finite();
        self.active_seconds = next;
        b.sessions += 1;
        b.active_seconds += row.active_seconds;
        b.verify_calls += i64::from(row.verify_calls);
        b.compile_ms += i128::from(row.compile_ms);
        for (total, bucket, value, name) in [
            (
                &mut self.usage.proof_tokens,
                &mut b.reported_total_tokens,
                row.reported_total_tokens,
                "proof",
            ),
            (
                &mut self.usage.input_tokens,
                &mut b.reported_input_tokens,
                row.reported_input_tokens,
                "input",
            ),
            (
                &mut self.usage.output_tokens,
                &mut b.reported_output_tokens,
                row.reported_output_tokens,
                "output",
            ),
        ] {
            if let Some(sum) = total.checked_add(value) {
                *total = sum;
            } else {
                self.usage_overflow.get_or_insert(name);
            }
            if let Some(sum) = bucket.checked_add(value) {
                *bucket = sum;
            } else {
                self.token_overflow = true;
            }
        }
    }

    pub(super) fn publish(
        self,
        scope: SessionScope,
        buckets: Vec<SessionBucketRollup>,
        checkpoint_refs: Vec<SessionNodeRef>,
        failed_false_refs: Vec<SessionNodeRef>,
        recent: Vec<RecentCompletionRecord>,
    ) -> PublishedSessions {
        PublishedSessions {
            scope,
            count: self.count,
            active_seconds: if self.seconds_overflow {
                Err(())
            } else {
                Ok(self.active_seconds)
            },
            usage: match self.usage_overflow {
                Some(col) => Err(col),
                None => Ok(self.usage),
            },
            recent,
            rollup: Arc::new(SessionRollup {
                buckets,
                checkpoint_refs,
                failed_false_refs,
                token_overflow: self.token_overflow,
            }),
        }
    }
}

/// Only distinct output keys survive each row. In particular, never intern
/// every task/node/outcome or retain an ID index on the streaming path.
#[derive(Default)]
struct Grouped {
    totals: Totals,
    buckets: BTreeMap<(String, String, String), SessionBucketRollup>,
    checkpoints: BTreeSet<SessionNodeRef>,
    failures: BTreeSet<SessionNodeRef>,
}

impl Grouped {
    fn add(&mut self, row: DecodedRow) {
        let key = (row.member_key, row.model_id, row.harness);
        if row.saved_checkpoint || row.outcome == "FAILED_FALSE" {
            let reference = SessionNodeRef {
                member_key: key.0.clone(),
                task_id: row.task_id,
                node_id: row.node_id,
                node_version: row.node_version,
            };
            if row.saved_checkpoint {
                self.checkpoints.insert(reference.clone());
            }
            if row.outcome == "FAILED_FALSE" {
                self.failures.insert(reference);
            }
        }
        self.totals
            .add(self.buckets.entry(key).or_default(), &row.metrics);
    }

    fn finish(self, scope: SessionScope, recent: Vec<RecentCompletionRecord>) -> PublishedSessions {
        let buckets = self
            .buckets
            .into_iter()
            .map(
                |((member_key, model_id, harness), stats)| SessionBucketRollup {
                    member_key,
                    model_id,
                    harness,
                    ..stats
                },
            )
            .collect();
        self.totals.publish(
            scope,
            buckets,
            self.checkpoints.into_iter().collect(),
            self.failures.into_iter().collect(),
            recent,
        )
    }
}

pub(super) async fn stream_grouped(
    db: &mut PgConnection,
    include_raw_sessions: bool,
) -> Result<(Arc<PublishedSessions>, Option<Vec<ContributionSession>>), DataError> {
    let mut groups = Grouped::default();
    // Only explicit legacy raw projections require a Vec in their response.
    // It never enters the cache or the compact dashboard/leaderboard path.
    let mut raw = include_raw_sessions.then(Vec::new);
    {
        let mut rows = sqlx::query(FULL_SESSIONS).bind(None::<i64>).fetch(&mut *db);
        while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
            let row = DecodedRow::from_pg(&row?)?;
            if let Some(raw) = &mut raw {
                raw.push(row.to_raw());
            }
            groups.add(row);
            if groups.totals.count.is_multiple_of(YIELD_EVERY_ROWS) {
                tokio::task::yield_now().await;
            }
        }
    }
    let scope = SessionScope::read(db).await?;
    let recent = list(
        db,
        sqlx::query(include_str!("../../recent_completions.sql")),
    )
    .await?;
    let published = tokio::task::spawn_blocking(move || groups.finish(scope, recent))
        .await
        .map_err(|_| DataError::Unavailable("contribution session fold interrupted".into()))?;
    Ok((Arc::new(published), raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64) -> DecodedRow {
        DecodedRow {
            session_id: id,
            task_id: "task".into(),
            node_id: "node".into(),
            node_version: 1,
            member_key: format!("m{}", id % 2),
            model_id: "model".into(),
            harness: "cli".into(),
            metrics: Metrics {
                active_seconds: if id == 1 { 1e16 } else { 0.1 },
                verify_calls: 2,
                compile_ms: i64::MAX,
                reported_input_tokens: 1 << 65,
                reported_output_tokens: 3,
                reported_total_tokens: (1 << 65) + 3,
            },
            saved_checkpoint: id % 2 == 0,
            outcome: "FAILED_FALSE".into(),
            ended_at: None,
        }
    }

    #[test]
    fn ordered_stream_matches_index_after_correction_and_out_of_order_insert() {
        let scope = super::super::tests::scope("db", 1, 5, 6, &[]);
        let mut store = SessionsStore::new(scope.clone());
        let mut old = row(1);
        old.member_key = "old".into();
        old.saved_checkpoint = true;
        store.apply_delta(vec![old, row(3), row(4)], scope.clone());
        assert_eq!(store.plan(4, 4, vec![1, 2]), Refresh::Patch(vec![1, 2]));
        store.apply_delta(vec![row(1), row(2)], scope.clone());
        let indexed = store.fold_published();

        let mut stream = Grouped::default();
        for id in 1..=4 {
            stream.add(row(id));
        }
        let grouped = stream.finish(scope, Vec::new());
        assert_eq!(grouped.rollup, indexed.rollup);
        assert_eq!(grouped.usage, indexed.usage);
        assert_eq!(
            grouped.active_seconds.unwrap().to_bits(),
            1e16_f64.to_bits()
        );
        assert_eq!(grouped.active_seconds, indexed.active_seconds);
        assert_eq!(grouped.usage.unwrap().proof_tokens, (1 << 67) + 12);
        assert_eq!(grouped.rollup.buckets.len(), 2);
        assert_eq!(
            grouped.rollup.buckets[0].compile_ms,
            i128::from(i64::MAX) * 2
        );
        assert_eq!(grouped.rollup.checkpoint_refs.len(), 1);
        assert_eq!(grouped.rollup.failed_false_refs.len(), 2);
    }
}
