use super::{execute_error, MigrationError};
use sqlx::Transaction;

pub(super) const VERSION: i32 = 26123005;

pub(super) async fn verify(tx: &mut Transaction<'_, sqlx::Postgres>) -> Result<(), MigrationError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT to_regclass(format('%I.points_claim_outbox', current_schema())) IS NOT NULL",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(execute_error)?;
    if !exists {
        return Err(MigrationError::Drift(
            "26123005: points_claim_outbox is missing".into(),
        ));
    }
    let required = [
        "event_id",
        "claim_type",
        "task_id",
        "node_id",
        "node_version",
        "member_id",
        "difficulty",
        "settled_at",
        "source_leaf",
        "extra_evidence",
        "retry_at",
        "attempts",
        "delivered_at",
        "decision",
        "wire_key_version",
    ];
    let found: i64 = sqlx::query_scalar(
        "SELECT count(*) FILTER (WHERE column_name = ANY($1::text[]))
                + count(*) FILTER (
                    WHERE column_name = ANY($2::text[]) AND is_nullable = 'NO'
                  )
           FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = 'points_claim_outbox'
           AND column_name = ANY($1::text[])",
    )
    .bind(required.to_vec())
    .bind(
        [
            "event_id",
            "claim_type",
            "task_id",
            "node_id",
            "node_version",
            "member_id",
            "difficulty",
            "settled_at",
            "source_leaf",
            "extra_evidence",
            "retry_at",
            "attempts",
            "wire_key_version",
        ]
        .to_vec(),
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(execute_error)?;
    if found != 28 {
        return Err(MigrationError::Drift(
            "26123005: points_claim_outbox has incomplete columns".into(),
        ));
    }
    let constraints_ok: bool = sqlx::query_scalar(
        "SELECT
            EXISTS (
                SELECT FROM pg_constraint
                 WHERE conrelid = to_regclass(format('%I.points_claim_outbox', current_schema()))
                   AND contype = 'p'
                   AND pg_get_constraintdef(oid) = 'PRIMARY KEY (event_id)'
            )
            AND EXISTS (
                SELECT FROM pg_constraint
                 WHERE conrelid = to_regclass(format('%I.points_claim_outbox', current_schema()))
                   AND contype = 'u'
                   AND pg_get_constraintdef(oid) =
                       'UNIQUE (claim_type, task_id, node_id, node_version, source_leaf)'
            )
            AND EXISTS (
                SELECT FROM pg_constraint
                 WHERE conrelid = to_regclass(format('%I.points_claim_outbox', current_schema()))
                   AND contype = 'c' AND convalidated
                   AND pg_get_constraintdef(oid) LIKE 'CHECK%claim_type%'
            )
            AND EXISTS (
                SELECT FROM pg_constraint
                 WHERE conrelid = to_regclass(format('%I.points_claim_outbox', current_schema()))
                   AND contype = 'c' AND convalidated
                   AND pg_get_constraintdef(oid) LIKE 'CHECK%wire_key_version%'
            )",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(execute_error)?;
    if !constraints_ok {
        return Err(MigrationError::Drift(
            "26123005: points_claim_outbox constraints are incomplete".into(),
        ));
    }
    Ok(())
}
