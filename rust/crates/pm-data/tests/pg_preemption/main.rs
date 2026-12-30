//! PostgreSQL 16 coverage for the two-phase long-held lease preemption protocol.

use pm_data::{
    DataError, McpProverRepository, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories,
};
use pm_domain::{ClaimNodeRequest, NoticeFeedQuery, RequestPreemption, SaveCheckpointRequest};
use std::sync::Arc;

#[path = "../common/test_schema.rs"]
mod test_schema;

include!("helpers.rs");
include!("transfer.rs");
include!("eligibility.rs");
include!("timing.rs");
