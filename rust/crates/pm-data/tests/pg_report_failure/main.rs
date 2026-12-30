//! Issue #411 §3.2c: PostgreSQL 16 contract for `report_failure` falsification tracking,
//! two-family `NEEDS_REPLAN` corroboration, `FAILED_FALSE` session outcome, and replay idempotency.

use pm_data::{DataError, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{
    ClaimNodeRequest, CountCounterexampleInput, ReportFailureRequest, MAX_COUNT_BOUND,
};
use sqlx::Row;

#[path = "../common/test_schema.rs"]
mod test_schema;

include!("helpers.rs");
include!("corroboration.rs");
include!("count_evidence.rs");
