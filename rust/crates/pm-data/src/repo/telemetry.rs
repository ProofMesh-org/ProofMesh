use super::*;
use sqlx::Row;

// The global series use Python's nearest (ties-to-even) zero-based rank.
// Per-dimension attempts instead use nearest-rank percentiles and include
// negative-wait attempts in the rate denominator, but not in the percentiles.
const LATENCY: &str = "WITH samples AS (
    SELECT v.series, v.ms FROM verification_jobs j CROSS JOIN LATERAL (VALUES
        ('wait', CASE WHEN first_claimed_at >= created_at THEN 1000*(first_claimed_at-created_at) END),
        ('duration', CASE WHEN status='DONE' AND completed_at >= started_at THEN 1000*(completed_at-started_at) END)
    ) v(series,ms) WHERE v.ms IS NOT NULL
), ranked AS (
    SELECT series, ms, row_number() OVER(PARTITION BY series ORDER BY ms)-1 AS idx,
           count(*) OVER(PARTITION BY series) AS n FROM samples
) SELECT series, max(n) AS samples, max(ms) AS max,
    max(ms) FILTER(WHERE idx=round(0.50::float8*(n-1))) AS p50,
    max(ms) FILTER(WHERE idx=round(0.95::float8*(n-1))) AS p95
FROM ranked GROUP BY series";

const GROUPS: &str = "SELECT d.dimension,d.key,count(*) AS samples,
    percentile_disc(0.5) WITHIN GROUP(ORDER BY a.wait_seconds) FILTER(WHERE a.wait_seconds>=0) AS p50,
    percentile_disc(0.95) WITHIN GROUP(ORDER BY a.wait_seconds) FILTER(WHERE a.wait_seconds>=0) AS p95,
    sum(a.expired)::float8/count(*) AS expired, sum(a.retry)::float8/count(*) AS retry
FROM verification_attempts a JOIN verification_jobs j USING(job_id)
CROSS JOIN LATERAL (VALUES ('class',j.job_class),('worker',a.worker_id),('member',a.member_id)) d(dimension,key)
WHERE d.key IS NOT NULL GROUP BY d.dimension,d.key";

// Binary-to-decimal formatting rounds the original binary float directly, as
// Python round(x, ndigits) does (scaling x first can introduce a second rounding).
fn decimal(x: f64, places: usize) -> f64 {
    format!("{x:.places$}").parse().expect("formatted f64")
}

pub(super) async fn load(db: &mut PgConnection) -> Result<QueueTelemetry, DataError> {
    let mut result = QueueTelemetry::default();
    for r in sqlx::query(LATENCY).fetch_all(&mut *db).await? {
        let summary = LatencySummary {
            samples: r.try_get("samples")?,
            p50: Some(decimal(r.try_get("p50")?, 1)),
            p95: Some(decimal(r.try_get("p95")?, 1)),
            max: Some(decimal(r.try_get("max")?, 1)),
        };
        match r.try_get::<&str, _>("series")? {
            "wait" => result.wait = summary,
            _ => result.duration = summary,
        }
    }
    for r in sqlx::query(GROUPS).fetch_all(&mut *db).await? {
        let group = match r.try_get::<&str, _>("dimension")? {
            "class" => &mut result.groups.by_class,
            "worker" => &mut result.groups.by_worker,
            _ => &mut result.groups.by_member,
        };
        group.insert(
            r.try_get("key")?,
            AttemptGroup {
                samples: r.try_get("samples")?,
                p50_wait_seconds: r.try_get::<Option<f64>, _>("p50")?.map(|v| decimal(v, 3)),
                p95_wait_seconds: r.try_get::<Option<f64>, _>("p95")?.map(|v| decimal(v, 3)),
                expired_rate: decimal(r.try_get("expired")?, 4),
                retry_rate: decimal(r.try_get("retry")?, 4),
            },
        );
    }
    let classes = sqlx::query_as::<_, (String, i64)>(
        "SELECT execution_class, count(*) FROM verification_attempts
         WHERE execution_class IS NOT NULL GROUP BY execution_class",
    )
    .fetch_all(db)
    .await?;
    result.attempt_classes = classes.into_iter().collect();
    Ok(result)
}

pub(super) async fn notes(db: &mut PgConnection) -> Result<Vec<TaskNote>, DataError> {
    let rows = sqlx::query(
        "SELECT note_id, task_id, node_id, author_member, author_role, kind, authority,
                content, created_at FROM task_notes ORDER BY note_id DESC LIMIT 20",
    )
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(TaskNote {
                note_id: r.try_get("note_id")?,
                task_id: r.try_get("task_id")?,
                node_id: r.try_get("node_id")?,
                author_member: r.try_get("author_member")?,
                author_role: r.try_get("author_role")?,
                kind: r.try_get("kind")?,
                authority: r.try_get("authority")?,
                content: r.try_get("content")?,
                created_at: r.try_get("created_at")?,
            })
        })
        .collect()
}
