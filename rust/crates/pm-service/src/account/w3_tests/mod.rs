//! Unit tests for `C-005` (`POST /auth/github/account` 401 vs 403) and
//! `C-007` (`POST /api/admin/github` `expected_roles` CAS normalization).

use super::*;
use async_trait::async_trait;
use pm_data::{AccountAdminRepository, AuthRepository, DataError};
use pm_domain::{
    AdminMemberTokenRecord, AdminNodeDetail, ContributorCorrection, ContributorCorrectionResult,
    GitHubMemberRecord, GitHubSessionRecord, InsertPatParams, MaintenanceState, MemberPatRecord,
    MemberTokenRecord, PendingDeviceFlowRecord, ProverConfigureCommand, ProverInstanceRecord,
    ProverPulseResult, ProverSnapshotRaw, PublishNoticeDbParams, SiteNoticeRecord,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// Keep the test paths under account::w3_tests.
include!("stub.rs");
include!("github.rs");
include!("prover_pulse.rs");
