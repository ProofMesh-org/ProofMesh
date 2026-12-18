//! #725 B-batch E1 (#826, #833 §2.7): extended closeout ledger domain DTOs.
//!
//! Covers reviewer assignments, append-only contribution receipts (strictly
//! separate from `internal_score_events`), persistent auxiliary tasks, passive
//! project subscriptions, persistent cursor-paginated inbox items, E3
//! `ReactivationSuggestion` persistence, and cross-task authorized summaries.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::research_closeout::CloseoutDeliveryRecord;

pub const CONTRIBUTION_RECEIPT_KINDS: [&str; 3] =
    ["delivery_accepted", "review_completed", "aux_accepted"];

pub const AUX_STATES: [&str; 7] = [
    "open",
    "claimed",
    "handed_off",
    "submitted",
    "accepted",
    "cancelled",
    "expired",
];

pub const INBOX_ACK_ACTIONS: [&str; 2] = ["acked", "decided"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReviewAssignmentRecord {
    pub assignment_id: i64,
    pub delivery_id: i64,
    pub reviewer_member: String,
    pub assigned_by: String,
    pub status: String,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReviewQueueEntry {
    pub assignment: ReviewAssignmentRecord,
    pub delivery: CloseoutDeliveryRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AssignReviewerInput {
    pub delivery_id: i64,
    pub reviewer_member: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseReviewerInput {
    pub delivery_id: i64,
    #[serde(default)]
    pub reviewer_member: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContributionReceiptRecord {
    pub receipt_id: String,
    pub project_id: String,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<i64>,
    pub member_id: String,
    pub kind: String,
    pub units: i32,
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reversal_of: Option<String>,
    pub idempotency_key: String,
    pub issued_by: String,
    pub created_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IssueContributionReceiptInput {
    pub project_id: String,
    pub task_id: String,
    #[serde(default)]
    pub delivery_id: Option<i64>,
    pub member_id: String,
    pub kind: String,
    pub units: i32,
    #[serde(default)]
    pub note: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReverseContributionReceiptInput {
    pub receipt_id: String,
    #[serde(default)]
    pub note: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContributionReceiptPage {
    pub receipts: Vec<ContributionReceiptRecord>,
    pub has_more: bool,
    pub next_after_receipt_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuxTaskRecord {
    pub aux_id: String,
    pub project_id: String,
    pub task_id: String,
    pub kind: String,
    pub input_snapshot: String,
    pub state: String,
    pub created_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_member: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_instance: Option<String>,
    pub lease_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_member: Option<String>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CreateAuxTaskInput {
    pub aux_id: String,
    pub project_id: String,
    pub task_id: String,
    pub kind: String,
    #[serde(default)]
    pub input_snapshot: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClaimAuxTaskInput {
    pub aux_id: String,
    pub instance_id: String,
    pub ttl_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RenewAuxTaskInput {
    pub aux_id: String,
    pub instance_id: String,
    pub lease_epoch: u64,
    pub ttl_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HandoffAuxTaskInput {
    pub aux_id: String,
    pub instance_id: String,
    pub lease_epoch: u64,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SubmitAuxTaskInput {
    pub aux_id: String,
    pub instance_id: String,
    pub lease_epoch: u64,
    pub result: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CancelAuxTaskInput {
    pub aux_id: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AcceptAuxTaskInput {
    pub aux_id: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectSubscriptionRecord {
    pub project_id: String,
    pub member_id: String,
    pub created_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionInput {
    pub project_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InboxItemRecord {
    pub inbox_id: i64,
    pub project_id: String,
    pub task_id: String,
    pub recipient_member: String,
    pub recipient_instance: String,
    pub event_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<u64>,
    pub kind: String,
    pub payload: Value,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<f64>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InboxEventInput {
    pub event_id: u64,
    #[serde(default)]
    pub work_id: Option<u64>,
    pub kind: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub due_at: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IngestInboxInput {
    pub project_id: String,
    pub task_id: String,
    #[serde(default)]
    pub recipient_member: Option<String>,
    pub recipient_instance: String,
    pub events: Vec<InboxEventInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AckInboxInput {
    pub inbox_id: i64,
    pub instance_id: String,
    #[serde(default)]
    pub action: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EscalateInboxInput {
    #[serde(default)]
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InboxPage {
    pub items: Vec<InboxItemRecord>,
    pub has_more: bool,
    pub next_after_inbox_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum CancelAuxTaskOutcome {
    Cancelled(AuxTaskRecord),
    NotFound,
    Forbidden,
    InvalidState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpsertReactivationOutcome {
    Created,
    Merged { added_routes: usize },
    Unchanged,
    MetadataConflict,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CloseoutTaskSummary {
    pub project_id: String,
    pub task_id: String,
    pub deliveries_pending: u64,
    pub deliveries_accepted: u64,
    pub deliveries_repair: u64,
    pub deliveries_disputed: u64,
    pub deliveries_retracted: u64,
    pub aux_open: u64,
    pub aux_claimed: u64,
    pub aux_submitted: u64,
    pub pending_reviews: u64,
    pub reactivation_suggestions: u64,
}
