//! Issue #1093 end-to-end HTTP tests on PostgreSQL 16: proves production
//! `build_host_router` wiring shares one in-memory presence tracker between MCP
//! and live services, and that HTTP MCP `ping` writes neither `member_presence`,
//! `global_receipts` nor node lease fields.

use super::{build_host_router, create_test_schema, lookup, HostConfig};
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use pm_data::{PgPoolConfig, PgPoolHandle};
use serde_json::{json, Value};
use sqlx::Row;
use tower::ServiceExt;

const HOST_SECRET: &str = "pm_host_1093_secret_0123456789abcdef0123456789ab";
const ADA_SECRET: &str = "pm_ada_1093_secret_0123456789abcdef0123456789abcd";
const BOB_SECRET: &str = "pm_bob_1093_secret_0123456789abcdef0123456789abcd";
const PLAN_SECRET: &str = "pm_plan_1093_secret_0123456789abcdef0123456789abc";
const VERIF_SECRET: &str = "pm_verif_1093_secret_0123456789abcdef0123456789ab";
const CARA_SECRET: &str = "pm_cara_1093_secret_0123456789abcdef0123456789abc";

// Keep helpers and the libtest name in tests::presence_pg.
include!("helpers.rs");
include!("http_ping.rs");
include!("assertions.rs");
