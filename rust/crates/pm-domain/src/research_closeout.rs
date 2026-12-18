//! #725 B-batch E1 (#826, #833): server-side closeout delivery ledger types.
//!
//! Shared DTOs and pure helpers between the PostgreSQL repository, the service
//! layer and the HTTP router. Long exploration directions (up to 4096 Unicode
//! characters) are normalized to trimmed LF text and indexed via their
//! lowercase SHA-256 hex digest (`direction_sha256`).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write;

/// Status of a submitted delivery while it waits for (or has received) review.
pub const DELIVERY_STATUS_PENDING_REVIEW: &str = "delivered_pending_review";
pub const DELIVERY_STATUS_ACCEPTED: &str = "accepted";
pub const DELIVERY_STATUS_REPAIR: &str = "repair";
pub const DELIVERY_STATUS_DISPUTED: &str = "disputed";
pub const DELIVERY_STATUS_RETRACTED: &str = "retracted";

/// All valid delivery status values.
pub const DELIVERY_STATUSES: [&str; 5] = [
    DELIVERY_STATUS_PENDING_REVIEW,
    DELIVERY_STATUS_ACCEPTED,
    DELIVERY_STATUS_REPAIR,
    DELIVERY_STATUS_DISPUTED,
    DELIVERY_STATUS_RETRACTED,
];

/// Statuses that keep blocking a plain `new` attempt for the same delivery
/// fingerprint (mirrors the Closeout A ledger `delivery_blocker` rule).
pub const DELIVERY_BLOCKING_STATUSES: [&str; 2] =
    [DELIVERY_STATUS_PENDING_REVIEW, DELIVERY_STATUS_ACCEPTED];

/// Attempt purposes that are explicit, auditable re-attempts of a pending
/// fingerprint instead of a silent duplicate.
pub const DELIVERY_EXPLICIT_PURPOSES: [&str; 4] = [
    "repair",
    "new_evidence",
    "new_version",
    "independent_reproduce",
];

/// The documented `attempt_purpose` contract: `new` is the ordinary attempt;
/// the explicit purposes (`repair`, `new_evidence`, `new_version`,
/// `independent_reproduce`) and same-work recovery purposes
/// (`handover_recovery`, `recovered_handoff`) may bypass the pending-review
/// duplicate block for the matching work order.
pub const DELIVERY_ATTEMPT_PURPOSES: [&str; 7] = [
    "new",
    "repair",
    "new_evidence",
    "new_version",
    "independent_reproduce",
    "handover_recovery",
    "recovered_handoff",
];

/// Review actions accepted by `POST /api/research/closeout/deliveries/decision`.
pub const DELIVERY_DECISION_ACTIONS: [&str; 4] = ["accepted", "repair", "disputed", "retracted"];

/// Member-produced `exploration_events.kind` values allowed inside a delivery's
/// `event_ids` list (mirrors `pm-data::repo::cluster` exploration attribution;
/// excludes host/planner events such as `revoked`, `candidate_rejected`,
/// `candidate_returned`, `adopted` and `goldbach_issued`).
pub const ALLOWED_PRODUCER_EVENT_KINDS: [&str; 11] = [
    "conjecture",
    "observation",
    "question",
    "checkpoint",
    "blocked",
    "complete",
    "handoff",
    "claimed",
    "candidate",
    "draft_check",
    "lean_verified",
];

/// `exploration_events.kind` values accepted as proof that a former lease
/// holder validly completed/handed off `(work_id, epoch, operator, agent)` when
/// recording a post-handoff backfill (provided the epoch was never `revoked`).
pub const HANDOFF_BACKFILL_EVENT_KINDS: [&str; 2] = ["handoff", "complete"];

/// Returns true when `value` is a canonical lowercase 64-character SHA-256 hex digest.
pub fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// Canonicalizes a free-text exploration direction: converts CRLF to LF and
/// trims leading/trailing whitespace without altering internal lines.
pub fn normalize_direction(value: &str) -> String {
    value.replace("\r\n", "\n").trim().to_string()
}

/// Lowercase SHA-256 hex digest of a canonical UTF-8 direction string.
pub fn direction_sha256(direction: &str) -> String {
    let digest = Sha256::digest(direction.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Collision-free, control-character-free advisory-lock key for a delivery
/// fingerprint scope.
pub fn canonical_fingerprint_key(
    project_id: &str,
    task_id: &str,
    target_version: u64,
    direction_sha256: &str,
    input_fingerprint: &str,
) -> String {
    serde_json::json!([
        project_id,
        task_id,
        target_version,
        direction_sha256,
        input_fingerprint,
    ])
    .to_string()
}

/// Returns a sorted, deduplicated copy of `event_ids`.
pub fn normalize_event_ids(event_ids: &[u64]) -> Vec<u64> {
    event_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Authoritative exploration work-order snapshot used to verify a delivery
/// against the server-side source of truth (`explorations` / lease fields).
#[derive(Debug, Clone, PartialEq)]
pub struct CloseoutWorkOrder {
    pub work_id: i64,
    pub task_id: String,
    pub node_id: String,
    pub version: u64,
    pub direction: String,
    pub operator: Option<String>,
    pub agent: Option<String>,
    pub epoch: u64,
    pub status: String,
    pub expires_at: Option<f64>,
}

/// Authoritative `exploration_events` row used to verify `event_ids` and
/// post-handoff backfill provenance inside the recording transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseoutWorkEvent {
    pub event_id: u64,
    pub work_id: u64,
    pub operator: String,
    pub agent: String,
    pub epoch: u64,
    pub kind: String,
}

/// One persisted delivery receipt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloseoutDeliveryRecord {
    pub delivery_id: i64,
    pub project_id: String,
    pub task_id: String,
    pub target_version: u64,
    pub direction: String,
    pub direction_sha256: String,
    pub input_fingerprint: String,
    pub attempt_purpose: String,
    pub work_id: u64,
    pub member_id: String,
    pub instance_id: String,
    pub epoch: u64,
    pub event_ids: Vec<u64>,
    pub status: String,
    pub review_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_delivery_id: Option<i64>,
    pub created_at: f64,
    pub updated_at: f64,
}

/// True when two delivery records represent the exact same submission payload
/// (ignoring server-assigned identifiers, review status/version and timestamps).
pub fn same_receipt_content(a: &CloseoutDeliveryRecord, b: &CloseoutDeliveryRecord) -> bool {
    a.project_id == b.project_id
        && a.task_id == b.task_id
        && a.target_version == b.target_version
        && a.direction == b.direction
        && a.direction_sha256 == b.direction_sha256
        && a.input_fingerprint == b.input_fingerprint
        && a.attempt_purpose == b.attempt_purpose
        && a.work_id == b.work_id
        && a.member_id == b.member_id
        && a.instance_id == b.instance_id
        && a.epoch == b.epoch
        && a.event_ids == b.event_ids
        && a.supersedes_delivery_id == b.supersedes_delivery_id
}

/// One append-only audit entry for a delivery (submission, review decision or
/// retraction).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloseoutDeliveryEventRecord {
    pub event_id: i64,
    pub delivery_id: i64,
    pub actor_member: String,
    pub actor_role: String,
    pub action: String,
    pub note: String,
    pub created_at: f64,
}

/// `POST /api/research/closeout/deliveries` request body. Member identity and
/// status are filled server-side from the authenticated session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CloseoutDeliverySubmission {
    pub project_id: String,
    pub task_id: String,
    pub target_version: u64,
    pub direction: String,
    pub input_fingerprint: String,
    pub attempt_purpose: String,
    pub work_id: u64,
    pub instance_id: String,
    pub epoch: u64,
    #[serde(default)]
    pub event_ids: Vec<u64>,
    /// Optional reference to an earlier `repair` or `retracted` delivery by the
    /// same member for the same `(project_id, task_id, direction)`.
    #[serde(default)]
    pub supersedes_delivery_id: Option<i64>,
}

/// `GET /api/research/closeout/deliveries` query with keyset pagination.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloseoutDeliveryListQuery {
    pub project_id: String,
    pub task_id: String,
    #[serde(default)]
    pub after_delivery_id: Option<i64>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// One page of closeout deliveries returned by the repository.
#[derive(Debug, Clone, PartialEq)]
pub struct CloseoutDeliveryPage {
    pub deliveries: Vec<CloseoutDeliveryRecord>,
    pub has_more: bool,
    pub next_after_delivery_id: Option<i64>,
}

/// Query for the delivery dedup check (`GET` or `POST /delivery-blocker`).
/// Callers supply `direction`, `direction_sha256`, or both (when both are
/// present they must agree).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CloseoutDeliveryBlockerQuery {
    pub project_id: String,
    pub task_id: String,
    pub target_version: u64,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub direction_sha256: Option<String>,
    pub input_fingerprint: String,
    pub attempt_purpose: String,
    #[serde(default)]
    pub work_id: Option<u64>,
}

/// `POST /api/research/closeout/deliveries/decision` request body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CloseoutDeliveryDecision {
    pub delivery_id: i64,
    /// The delivery epoch the reviewer observed; stale generations are rejected.
    pub epoch: u64,
    pub action: String,
    #[serde(default)]
    pub note: String,
    /// Optional optimistic-concurrency guard on `delivery.review_version`.
    #[serde(default)]
    pub expected_review_version: Option<u64>,
    /// Optional optimistic-concurrency guard on `delivery.status`.
    #[serde(default)]
    pub expected_status: Option<String>,
}

/// Authority inputs checked atomically inside `record_closeout_delivery`.
#[derive(Debug, Clone, PartialEq)]
pub struct CloseoutDeliveryAuthorityCheck {
    /// Empty means whole task; non-empty allows the listed node IDs and their
    /// descendants in the same task.
    pub node_scope: Vec<String>,
    /// Current server timestamp (seconds since epoch) used for lease expiry.
    pub now: f64,
    /// Whether the caller is allowed to see cross-member identifiers in
    /// duplicate-delivery blocker messages.
    pub viewer_privileged: bool,
}

/// Transactional outcome of recording one closeout delivery.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum RecordCloseoutDeliveryOutcome {
    Stored {
        delivery: CloseoutDeliveryRecord,
        created: bool,
    },
    WorkOrderNotFound,
    TaskMismatch,
    StaleVersion {
        current_version: u64,
    },
    DirectionMismatch,
    NodeOutOfScope,
    LeaseNotHeld,
    InstanceMismatch,
    LeaseExpired,
    LeaseStatusInvalid {
        status: String,
    },
    StaleEpoch {
        current_epoch: u64,
    },
    AttemptRevoked,
    InvalidEvents {
        missing_or_mismatched: Vec<u64>,
    },
    ReceiptContentConflict,
    InvalidSupersedes {
        reason: String,
    },
    DuplicateBlocked {
        reason: String,
    },
}

/// Returns a stable blocker reason when an active (pending-review or accepted)
/// delivery already holds the same fingerprint. Plain `new` attempts are
/// blocked; explicit purposes (`repair`, `new_evidence`, `new_version`,
/// `independent_reproduce`) and same-work recovery (`handover_recovery`,
/// `recovered_handoff`) stay allowed. Cross-member identifiers are redacted
/// unless `privileged` is true or `viewer` matches the blocking delivery's
/// member.
pub fn delivery_blocker_reason(
    active: &[CloseoutDeliveryRecord],
    query: &CloseoutDeliveryBlockerQuery,
    viewer: Option<&str>,
    privileged: bool,
) -> Option<String> {
    let explicit = DELIVERY_EXPLICIT_PURPOSES.contains(&query.attempt_purpose.as_str());
    let same_work_recovery = matches!(
        query.attempt_purpose.as_str(),
        "handover_recovery" | "recovered_handoff"
    );
    for item in active {
        if !DELIVERY_BLOCKING_STATUSES.contains(&item.status.as_str()) {
            continue;
        }
        if same_work_recovery && query.work_id == Some(item.work_id) {
            continue;
        }
        if explicit {
            continue;
        }
        if privileged || viewer == Some(item.member_id.as_str()) {
            return Some(format!(
                "duplicate_delivery_pending_review: work_id={} epoch={} member={} status={} purpose={}",
                item.work_id, item.epoch, item.member_id, item.status, query.attempt_purpose
            ));
        }
        return Some(format!(
            "duplicate_delivery_pending_review: status={} purpose={} (held by another member)",
            item.status, query.attempt_purpose
        ));
    }
    None
}
