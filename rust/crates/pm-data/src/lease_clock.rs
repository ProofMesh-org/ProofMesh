use crate::DataError;

// Sample the primary in a separate statement *after* the serializing locks.
// Transaction/statement start time can predate a lock wait. Taking the maximum
// with a Host clock would let a fast replica free a still-occupied slot.
pub(crate) async fn lease_now(
    db: &mut sqlx::PgConnection,
    caller_now: f64,
) -> Result<f64, DataError> {
    #[cfg(debug_assertions)]
    if simulated_fixture_time(caller_now) {
        let fixture: bool =
            sqlx::query_scalar("SELECT current_schema() ~ '^pm_.*_[0-9a-f]{16,32}$'")
                .fetch_one(&mut *db)
                .await?;
        if fixture {
            return Ok(caller_now);
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = caller_now;
    primary_now(db).await
}

pub(crate) async fn primary_now(db: &mut sqlx::PgConnection) -> Result<f64, DataError> {
    Ok(
        sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
            .fetch_one(db)
            .await?,
    )
}

// Integration tests link the library without cfg(test). Disposable PG fixtures
// replay historical requests (including a 36-hour storage window) or advance
// Tokio's virtual clock. Compare to the injecting process, never to PostgreSQL:
// a Host/primary clock offset must not itself select the simulated clock.
#[cfg(debug_assertions)]
fn simulated_fixture_time(caller_now: f64) -> bool {
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    tokio::time::Instant::now().into_std() > Instant::now()
        || SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .is_ok_and(|now| (now.as_secs_f64() - caller_now).abs() > 86_400.0)
}
