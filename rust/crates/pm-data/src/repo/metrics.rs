//! Read-only PostgreSQL metrics repository aligned with `proofmesh/metrics.py`.

use std::collections::BTreeMap;

use async_trait::async_trait;
use pm_domain::{DbMetricsSnapshot, MetricCounterSample, SummaryAggregate, VerificationJobBucket};
use serde_json::Value;
use sqlx::Row;

use super::PgRepositories;
use crate::DataError;

#[async_trait]
pub trait MetricsRepository: Send + Sync {
    async fn metrics_snapshot(&self) -> Result<DbMetricsSnapshot, DataError>;
}

fn parse_labels_json(raw: &str) -> BTreeMap<String, String> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return BTreeMap::new();
    };
    map.into_iter()
        .map(|(k, v)| {
            let rendered = match v {
                Value::String(s) => s,
                other => other.to_string(),
            };
            (k, rendered)
        })
        .collect()
}

#[async_trait]
impl MetricsRepository for PgRepositories {
    async fn metrics_snapshot(&self) -> Result<DbMetricsSnapshot, DataError> {
        let mut tx = self.pool.begin_read_only().await?;

        let counter_rows = sqlx::query(
            "SELECT name, labels, value::double precision AS value
             FROM proofmesh_metrics
             ORDER BY name, labels",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut counters = Vec::with_capacity(counter_rows.len());
        for row in counter_rows {
            let name: String = row.try_get("name")?;
            let labels_raw: String = row.try_get("labels")?;
            let value: f64 = row.try_get("value")?;
            counters.push(MetricCounterSample {
                name,
                labels: parse_labels_json(&labels_raw),
                value,
            });
        }

        let job_rows = sqlx::query(
            "SELECT status, memory_tier, COUNT(*)::bigint AS count
             FROM verification_jobs
             GROUP BY status, memory_tier
             ORDER BY status, memory_tier",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut verification_jobs = Vec::with_capacity(job_rows.len());
        for row in job_rows {
            verification_jobs.push(VerificationJobBucket {
                status: row.try_get("status")?,
                memory_tier: row.try_get("memory_tier")?,
                count: row.try_get("count")?,
            });
        }

        let wait_row = sqlx::query(
            "SELECT COUNT(*)::bigint AS count,
                    COALESCE(SUM(first_claimed_at - created_at), 0.0)::double precision AS total
             FROM verification_jobs
             WHERE first_claimed_at >= created_at",
        )
        .fetch_one(&mut *tx)
        .await?;
        let verification_wait_seconds = SummaryAggregate {
            count: wait_row.try_get("count")?,
            sum: wait_row.try_get("total")?,
        };

        let exec_row = sqlx::query(
            "SELECT COUNT(*)::bigint AS count,
                    COALESCE(SUM(duration_seconds), 0.0)::double precision AS total
             FROM verification_attempts
             WHERE duration_seconds >= 0",
        )
        .fetch_one(&mut *tx)
        .await?;
        let verification_execution_seconds = SummaryAggregate {
            count: exec_row.try_get("count")?,
            sum: exec_row.try_get("total")?,
        };

        let mut shared_sampling_total: f64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(value), 0.0)::double precision
             FROM proofmesh_metrics
             WHERE name = 'proofmesh_shared_sampling_total'",
        )
        .fetch_one(&mut *tx)
        .await?;
        if shared_sampling_total == 0.0 {
            shared_sampling_total = sqlx::query_scalar(
                "SELECT COALESCE(SUM(total_sampled), 0)::double precision
                 FROM verifier_consistency",
            )
            .fetch_one(&mut *tx)
            .await?;
        }

        let mut circuit_breaker_trips_total: f64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(value), 0.0)::double precision
             FROM proofmesh_metrics
             WHERE name = 'proofmesh_circuit_breaker_trips_total'",
        )
        .fetch_one(&mut *tx)
        .await?;
        if circuit_breaker_trips_total == 0.0 {
            circuit_breaker_trips_total = sqlx::query_scalar(
                "SELECT COUNT(*)::double precision
                 FROM verifier_consistency
                 WHERE tripped_at IS NOT NULL",
            )
            .fetch_one(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(DbMetricsSnapshot {
            counters,
            verification_jobs,
            verification_wait_seconds,
            verification_execution_seconds,
            shared_sampling_total,
            circuit_breaker_trips_total,
        })
    }
}
