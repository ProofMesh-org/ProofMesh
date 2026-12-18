//! #725 B-batch E1 (#826, #833): server-side closeout delivery ledger service.
//!
//! Deliveries are recorded under the authenticated member's identity (with
//! `instance_id` constrained to that member's namespace). First-time writes are
//! verified atomically inside a single PostgreSQL transaction against the
//! authoritative `explorations` row, node subtree scope, active lease or
//! verified non-revoked post-handoff backfill (`handoff`/`complete` event for
//! the exact `(work_id, epoch, operator, agent)`), attributed producer-kind
//! `exploration_events`, and per-fingerprint deduplication lock.
//!
//! Review decisions (`accepted`, `repair`, `disputed`) are restricted to
//! authorized `planner`/`admin` roles (until explicit reviewer assignment lands)
//! and reject self-review. Non-privileged callers see a uniform `NotFound` for
//! unknown deliveries and deliveries owned by other members to avoid existence
//! and status oracles.

use std::sync::Arc;

pub use pm_data::{DataError, ResearchCloseoutExtendedRepository, ResearchCloseoutRepository};
use pm_domain::research_closeout::{
    delivery_blocker_reason, direction_sha256, is_valid_sha256_hex, normalize_direction,
    normalize_event_ids, same_receipt_content, CloseoutDeliveryAuthorityCheck,
    CloseoutDeliveryBlockerQuery, CloseoutDeliveryDecision, CloseoutDeliveryEventRecord,
    CloseoutDeliveryListQuery, CloseoutDeliveryRecord, CloseoutDeliverySubmission,
    RecordCloseoutDeliveryOutcome, DELIVERY_ATTEMPT_PURPOSES, DELIVERY_DECISION_ACTIONS,
    DELIVERY_STATUSES, DELIVERY_STATUS_ACCEPTED, DELIVERY_STATUS_DISPUTED,
    DELIVERY_STATUS_PENDING_REVIEW, DELIVERY_STATUS_REPAIR, DELIVERY_STATUS_RETRACTED,
};
use pm_domain::{contains_proofmesh_secret, is_unsafe_invisible_char, DomainError};
use serde_json::{json, Value};

use crate::auth::{AuthContext, ReadRoute};
use crate::research_projects::{ProjectTaskBinding, ResearchProject, ResearchProjectCatalog};

pub const CLOSEOUT_ID_MAX_BYTES: usize = 128;
pub const CLOSEOUT_DIRECTION_MAX_CHARS: usize = 4096;
pub const CLOSEOUT_DIRECTION_MAX_BYTES: usize = 16 * 1024;
pub const CLOSEOUT_FINGERPRINT_MAX_BYTES: usize = 256;
pub const CLOSEOUT_NOTE_MAX_BYTES: usize = 2048;
pub const CLOSEOUT_EVENT_IDS_MAX: usize = 256;
pub const CLOSEOUT_LIST_MAX_LIMIT: i64 = 200;

/// Delivery ledger service behind the `/api/research/closeout/*` routes.
#[derive(Clone)]
pub struct ResearchCloseoutService {
    pub(crate) repo: Arc<dyn ResearchCloseoutRepository>,
    pub(crate) ext: Option<Arc<dyn ResearchCloseoutExtendedRepository>>,
    pub(crate) projects: Arc<ResearchProjectCatalog>,
}

impl ResearchCloseoutService {
    pub fn new(
        repo: Arc<dyn ResearchCloseoutRepository>,
        projects: Arc<ResearchProjectCatalog>,
    ) -> Self {
        Self {
            repo,
            ext: None,
            projects,
        }
    }

    pub fn with_extended(mut self, ext: Arc<dyn ResearchCloseoutExtendedRepository>) -> Self {
        self.ext = Some(ext);
        self
    }

    pub(crate) fn ext_repo(&self) -> Result<&dyn ResearchCloseoutExtendedRepository, DomainError> {
        self.ext.as_deref().ok_or_else(|| {
            DomainError::ServiceUnavailable(
                "research closeout extended repository is not wired".into(),
            )
        })
    }

    pub(crate) fn authorize(auth: &AuthContext) -> Result<(), DomainError> {
        auth.authorize(ReadRoute::ResearchCloseout)
    }

    pub(crate) fn is_privileged(auth: &AuthContext) -> bool {
        auth.planner() || auth.is_host_admin()
    }

    /// Requires a concrete member identity for member-scoped writes and audit
    /// rows. Called after [`Self::authorize`], so an authenticated credential
    /// lacking a `member_id` (such as a static `host_token`) receives `403`
    /// rather than `401`.
    pub(crate) fn member(auth: &AuthContext) -> Result<String, DomainError> {
        auth.member_id
            .clone()
            .filter(|member| !member.trim().is_empty())
            .ok_or_else(|| {
                DomainError::Forbidden("member identity required for this action".into())
            })
    }

    pub(crate) fn lookup_binding(
        &self,
        project_id: &str,
        task_id: &str,
        privileged: bool,
    ) -> Result<(&ResearchProject, &ProjectTaskBinding), DomainError> {
        let project = self
            .projects
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
            .ok_or_else(|| {
                DomainError::Forbidden("project is not in the server-approved catalogue".into())
            })?;
        let binding = project
            .task_bindings
            .iter()
            .find(|binding| binding.task_id == task_id)
            .ok_or_else(|| {
                DomainError::Forbidden("task is not bound to this research project".into())
            })?;
        if !binding.enabled && !privileged {
            // Match `ResearchProjectCatalog::public_view`, which omits disabled
            // bindings from non-privileged callers.
            return Err(DomainError::Forbidden(
                "task is not bound to this research project".into(),
            ));
        }
        Ok((project, binding))
    }

    pub(crate) fn active_binding(
        &self,
        project_id: &str,
        task_id: &str,
        privileged: bool,
    ) -> Result<(&ResearchProject, &ProjectTaskBinding), DomainError> {
        let (project, binding) = self.lookup_binding(project_id, task_id, privileged)?;
        if project.status != "active" {
            return Err(DomainError::Forbidden(
                "research project is not active".into(),
            ));
        }
        if !binding.enabled {
            return Err(DomainError::Forbidden("task binding is disabled".into()));
        }
        Ok((project, binding))
    }

    /// `POST /api/research/closeout/deliveries` — record one delivery receipt.
    pub async fn record_delivery(
        &self,
        auth: &AuthContext,
        input: &CloseoutDeliverySubmission,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let member = Self::member(auth)?;
        let privileged = Self::is_privileged(auth);
        if !now.is_finite() || now < 0.0 {
            return Err(DomainError::BadRequest("invalid timestamp".into()));
        }
        if input.work_id == 0 || input.epoch == 0 {
            return Err(DomainError::BadRequest(
                "work_id and epoch must be positive".into(),
            ));
        }
        if input.target_version > i64::MAX as u64
            || input.work_id > i64::MAX as u64
            || input.epoch > i64::MAX as u64
        {
            return Err(DomainError::BadRequest(
                "delivery identifiers are out of range".into(),
            ));
        }
        if input.event_ids.len() > CLOSEOUT_EVENT_IDS_MAX {
            return Err(DomainError::BadRequest(format!(
                "event_ids exceeds {CLOSEOUT_EVENT_IDS_MAX} entries"
            )));
        }
        for &event_id in &input.event_ids {
            if event_id == 0 || event_id > i64::MAX as u64 {
                return Err(DomainError::BadRequest(
                    "event_ids must be positive integers within BIGINT range".into(),
                ));
            }
        }
        if let Some(sup_id) = input.supersedes_delivery_id {
            if sup_id <= 0 {
                return Err(DomainError::BadRequest(
                    "supersedes_delivery_id must be positive".into(),
                ));
            }
        }
        let project_id = bounded_id(&input.project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(&input.task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let direction = bounded_direction(&input.direction, "direction")?;
        let dir_sha = direction_sha256(&direction);
        let input_fingerprint = bounded_id(
            &input.input_fingerprint,
            "input_fingerprint",
            CLOSEOUT_FINGERPRINT_MAX_BYTES,
        )?;
        let attempt_purpose = bounded_id(&input.attempt_purpose, "attempt_purpose", 64)?;
        if !DELIVERY_ATTEMPT_PURPOSES.contains(&attempt_purpose.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "unknown attempt_purpose: {attempt_purpose}"
            )));
        }
        let instance_id = bounded_id(&input.instance_id, "instance_id", CLOSEOUT_ID_MAX_BYTES)?;
        if !instance_belongs_to_member(&member, &instance_id) {
            return Err(DomainError::Forbidden(
                "instance_id does not belong to the authenticated member".into(),
            ));
        }
        let event_ids = normalize_event_ids(&input.event_ids);
        let role = auth
            .primary_role
            .clone()
            .unwrap_or_else(|| "member".to_string());
        let record = CloseoutDeliveryRecord {
            delivery_id: 0,
            project_id,
            task_id,
            target_version: input.target_version,
            direction,
            direction_sha256: dir_sha,
            input_fingerprint,
            attempt_purpose,
            work_id: input.work_id,
            member_id: member.clone(),
            instance_id,
            epoch: input.epoch,
            event_ids,
            status: DELIVERY_STATUS_PENDING_REVIEW.to_string(),
            review_version: 0,
            supersedes_delivery_id: input.supersedes_delivery_id,
            created_at: now,
            updated_at: now,
        };

        // 1) Fast-path idempotent read-back of an already-recorded receipt for
        //    this member. A later handoff, lease expiry, or project freeze does
        //    not invalidate reading back the caller's own recorded receipt.
        if let Some(existing) = self
            .repo
            .closeout_delivery_by_attempt(input.work_id, input.epoch, &member)
            .await
            .map_err(DataError::into_domain)?
        {
            if !same_receipt_content(&existing, &record) {
                let mut normalized_existing = existing.clone();
                normalized_existing.event_ids = normalize_event_ids(&existing.event_ids);
                if !same_receipt_content(&normalized_existing, &record) {
                    return Err(DomainError::Conflict(
                        "delivery receipt already recorded with different content".into(),
                    ));
                }
            }
            return Ok(json!({"delivery": existing, "duplicate": true}));
        }

        // 2) Server-approved project/task binding (catalogue is loaded once at
        //    host startup and immutable per process).
        let (_project, binding) =
            self.active_binding(&record.project_id, &record.task_id, privileged)?;
        if !binding
            .allowed_work_types
            .iter()
            .any(|kind| kind == "exploration")
        {
            return Err(DomainError::Forbidden(
                "task binding does not allow exploration deliveries".into(),
            ));
        }

        // 3) Single-transaction authoritative verification, fingerprint lock &
        //    insert.
        let submit_event = CloseoutDeliveryEventRecord {
            event_id: 0,
            delivery_id: 0,
            actor_member: member,
            actor_role: role,
            action: "submitted".to_string(),
            note: String::new(),
            created_at: now,
        };
        let check = CloseoutDeliveryAuthorityCheck {
            node_scope: binding.node_scope.clone(),
            now,
            viewer_privileged: privileged,
        };
        let outcome = self
            .repo
            .record_closeout_delivery(&record, &submit_event, &check)
            .await
            .map_err(DataError::into_domain)?;
        match outcome {
            RecordCloseoutDeliveryOutcome::Stored { delivery, created } => {
                Ok(json!({"delivery": delivery, "duplicate": !created}))
            }
            RecordCloseoutDeliveryOutcome::WorkOrderNotFound => Err(DomainError::NotFound(
                format!("exploration work order {}", record.work_id),
            )),
            RecordCloseoutDeliveryOutcome::TaskMismatch => Err(DomainError::BadRequest(
                "work order does not belong to the delivery task".into(),
            )),
            RecordCloseoutDeliveryOutcome::StaleVersion { current_version } => {
                Err(DomainError::Conflict(format!(
                    "stale delivery target version: current version is {current_version}"
                )))
            }
            RecordCloseoutDeliveryOutcome::DirectionMismatch => Err(DomainError::BadRequest(
                "direction does not match the exploration work order".into(),
            )),
            RecordCloseoutDeliveryOutcome::NodeOutOfScope => Err(DomainError::Forbidden(
                "work order node is outside the approved project scope".into(),
            )),
            RecordCloseoutDeliveryOutcome::LeaseNotHeld => Err(DomainError::Forbidden(
                "delivery member does not hold the exploration lease".into(),
            )),
            RecordCloseoutDeliveryOutcome::InstanceMismatch => Err(DomainError::Forbidden(
                "delivery instance does not match the lease holder agent".into(),
            )),
            RecordCloseoutDeliveryOutcome::LeaseExpired => Err(DomainError::Conflict(
                "exploration lease has expired and no handoff/complete event was recorded".into(),
            )),
            RecordCloseoutDeliveryOutcome::LeaseStatusInvalid { status } => {
                Err(DomainError::Conflict(format!(
                    "exploration work order status {status} is not eligible for this delivery"
                )))
            }
            RecordCloseoutDeliveryOutcome::StaleEpoch { current_epoch } => {
                Err(DomainError::Conflict(format!(
                    "stale work-order epoch: current epoch is {current_epoch}"
                )))
            }
            RecordCloseoutDeliveryOutcome::AttemptRevoked => Err(DomainError::Conflict(
                "exploration lease for this epoch was revoked; backfill is not allowed".into(),
            )),
            RecordCloseoutDeliveryOutcome::InvalidEvents {
                missing_or_mismatched,
            } => Err(DomainError::BadRequest(format!(
                "event_ids are not attributed producer events for work order {} epoch {}: {missing_or_mismatched:?}",
                record.work_id, record.epoch
            ))),
            RecordCloseoutDeliveryOutcome::ReceiptContentConflict => Err(DomainError::Conflict(
                "delivery receipt already recorded with different content".into(),
            )),
            RecordCloseoutDeliveryOutcome::InvalidSupersedes { reason } => {
                Err(DomainError::Conflict(reason))
            }
            RecordCloseoutDeliveryOutcome::DuplicateBlocked { reason } => {
                Err(DomainError::Conflict(reason))
            }
        }
    }

    /// `GET /api/research/closeout/deliveries` — planner/admin see every
    /// delivery in the task; other members see only their own receipts.
    /// Supports keyset pagination via `after_delivery_id` and `limit` (1..=200).
    pub async fn list_deliveries(
        &self,
        auth: &AuthContext,
        query: &CloseoutDeliveryListQuery,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let project_id = bounded_id(&query.project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(&query.task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let after_delivery_id = match query.after_delivery_id {
            None => 0,
            Some(value) if value >= 0 => value,
            Some(_) => {
                return Err(DomainError::BadRequest(
                    "after_delivery_id must be non-negative".into(),
                ))
            }
        };
        let limit = match query.limit {
            None => CLOSEOUT_LIST_MAX_LIMIT,
            Some(value) if (1..=CLOSEOUT_LIST_MAX_LIMIT).contains(&value) => value,
            Some(_) => {
                return Err(DomainError::BadRequest(format!(
                    "limit must be between 1 and {CLOSEOUT_LIST_MAX_LIMIT}"
                )))
            }
        };
        let privileged = Self::is_privileged(auth);
        // Paused/archived projects remain readable for audit after freeze;
        // disabled bindings stay hidden from non-privileged callers.
        self.lookup_binding(&project_id, &task_id, privileged)?;
        let member = if privileged {
            None
        } else {
            Some(Self::member(auth)?)
        };
        let page = self
            .repo
            .list_closeout_deliveries(
                &project_id,
                &task_id,
                member.as_deref(),
                after_delivery_id,
                limit,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "deliveries": page.deliveries,
            "scoped_to_member": !privileged,
            "has_more": page.has_more,
            "next_after_delivery_id": page.next_after_delivery_id,
        }))
    }

    /// `GET` / `POST /api/research/closeout/delivery-blocker` — read-only
    /// preview of the pending-review duplicate rule (`advisory: true`).
    pub async fn delivery_blocker(
        &self,
        auth: &AuthContext,
        query: &CloseoutDeliveryBlockerQuery,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let privileged = Self::is_privileged(auth);
        let viewer = if privileged {
            auth.member_id
                .clone()
                .filter(|member| !member.trim().is_empty())
        } else {
            Some(Self::member(auth)?)
        };
        let project_id = bounded_id(&query.project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(&query.task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let (direction_opt, dir_sha) = resolve_blocker_direction(
            query.direction.as_deref(),
            query.direction_sha256.as_deref(),
        )?;
        let input_fingerprint = bounded_id(
            &query.input_fingerprint,
            "input_fingerprint",
            CLOSEOUT_FINGERPRINT_MAX_BYTES,
        )?;
        let attempt_purpose = bounded_id(&query.attempt_purpose, "attempt_purpose", 64)?;
        if !DELIVERY_ATTEMPT_PURPOSES.contains(&attempt_purpose.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "unknown attempt_purpose: {attempt_purpose}"
            )));
        }
        if query.target_version > i64::MAX as u64
            || query
                .work_id
                .is_some_and(|work| work == 0 || work > i64::MAX as u64)
        {
            return Err(DomainError::BadRequest(
                "blocker query identifiers are out of range".into(),
            ));
        }
        self.active_binding(&project_id, &task_id, privileged)?;
        let normalized = CloseoutDeliveryBlockerQuery {
            project_id,
            task_id,
            target_version: query.target_version,
            direction: direction_opt.clone(),
            direction_sha256: Some(dir_sha.clone()),
            input_fingerprint,
            attempt_purpose,
            work_id: query.work_id,
        };
        let mut active = self
            .repo
            .list_active_closeout_deliveries(
                &normalized.project_id,
                &normalized.task_id,
                normalized.target_version,
                &dir_sha,
                &normalized.input_fingerprint,
            )
            .await
            .map_err(DataError::into_domain)?;
        if let Some(ref dir) = direction_opt {
            active.retain(|item| &item.direction == dir);
        }
        let reason = delivery_blocker_reason(&active, &normalized, viewer.as_deref(), privileged);
        Ok(json!({"blocked": reason.is_some(), "reason": reason, "advisory": true}))
    }

    /// `POST /api/research/closeout/deliveries/decision` — authorized review
    /// (`planner`/`admin`), dispute resolution, or author retraction.
    pub async fn decide_delivery(
        &self,
        auth: &AuthContext,
        input: &CloseoutDeliveryDecision,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let member = Self::member(auth)?;
        let privileged = Self::is_privileged(auth);
        if !now.is_finite() || now < 0.0 {
            return Err(DomainError::BadRequest("invalid timestamp".into()));
        }
        if input.delivery_id <= 0 {
            return Err(DomainError::BadRequest(
                "delivery_id must be positive".into(),
            ));
        }
        if input.epoch == 0 || input.epoch > i64::MAX as u64 {
            return Err(DomainError::BadRequest("epoch is out of range".into()));
        }
        if input
            .expected_review_version
            .is_some_and(|rv| rv > i64::MAX as u64)
        {
            return Err(DomainError::BadRequest(
                "expected_review_version is out of range".into(),
            ));
        }
        if let Some(ref expected_status) = input.expected_status {
            if !DELIVERY_STATUSES.contains(&expected_status.as_str()) {
                return Err(DomainError::BadRequest(format!(
                    "unknown expected_status: {expected_status}"
                )));
            }
        }
        if !DELIVERY_DECISION_ACTIONS.contains(&input.action.as_str()) {
            return Err(DomainError::BadRequest(
                "action must be accepted, repair, disputed or retracted".into(),
            ));
        }
        let note = bounded_note(&input.note, "note", CLOSEOUT_NOTE_MAX_BYTES)?;
        let not_found = || DomainError::NotFound("delivery not found".into());
        let delivery = self
            .repo
            .closeout_delivery_by_id(input.delivery_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(not_found)?;
        // Enforce visibility before any role, binding, epoch, or status error
        // so non-privileged callers cannot probe other members' deliveries.
        // An explicitly assigned non-author reviewer may inspect and review the
        // assigned delivery (but may not retract it).
        let assigned_reviewer = if !privileged && delivery.member_id != member {
            match &self.ext {
                Some(ext) => ext
                    .is_assigned_reviewer(delivery.delivery_id, &member)
                    .await
                    .map_err(DataError::into_domain)?,
                None => false,
            }
        } else {
            false
        };
        if !privileged && delivery.member_id != member && !assigned_reviewer {
            return Err(not_found());
        }
        self.active_binding(&delivery.project_id, &delivery.task_id, privileged)?;
        if input.action == "retracted" {
            if delivery.member_id != member {
                return Err(if assigned_reviewer || privileged {
                    DomainError::Forbidden(
                        "only the delivering member may retract this delivery".into(),
                    )
                } else {
                    not_found()
                });
            }
        } else {
            if delivery.member_id == member {
                return Err(DomainError::Forbidden(
                    "self-review is not allowed: another authorized reviewer must decide this delivery"
                        .into(),
                ));
            }
            if !privileged && !assigned_reviewer {
                return Err(not_found());
            }
        }
        let (allowed_from, target_status): (&[&str], &str) = match input.action.as_str() {
            "accepted" => (
                &[DELIVERY_STATUS_PENDING_REVIEW, DELIVERY_STATUS_DISPUTED],
                DELIVERY_STATUS_ACCEPTED,
            ),
            "repair" => (
                &[DELIVERY_STATUS_PENDING_REVIEW, DELIVERY_STATUS_DISPUTED],
                DELIVERY_STATUS_REPAIR,
            ),
            "disputed" => (
                &[DELIVERY_STATUS_PENDING_REVIEW, DELIVERY_STATUS_REPAIR],
                DELIVERY_STATUS_DISPUTED,
            ),
            _ => (
                &[
                    DELIVERY_STATUS_PENDING_REVIEW,
                    DELIVERY_STATUS_REPAIR,
                    DELIVERY_STATUS_DISPUTED,
                ],
                DELIVERY_STATUS_RETRACTED,
            ),
        };
        let actor_for_assignment = member.clone();
        let event = CloseoutDeliveryEventRecord {
            event_id: 0,
            delivery_id: delivery.delivery_id,
            actor_member: member,
            actor_role: auth
                .primary_role
                .clone()
                .unwrap_or_else(|| "member".to_string()),
            action: input.action.clone(),
            note,
            created_at: now,
        };
        let (updated, events) = self
            .repo
            .transition_closeout_delivery(
                delivery.delivery_id,
                input.epoch,
                input.expected_review_version,
                input.expected_status.as_deref(),
                allowed_from,
                target_status,
                &event,
            )
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(not_found)?;
        if input.action != "retracted" {
            if let Some(ext) = &self.ext {
                let _ = ext
                    .complete_reviewer_assignment(delivery.delivery_id, &actor_for_assignment, now)
                    .await;
            }
        }
        Ok(json!({"delivery": updated, "events": events}))
    }
}

fn resolve_blocker_direction(
    direction: Option<&str>,
    direction_sha: Option<&str>,
) -> Result<(Option<String>, String), DomainError> {
    let raw_dir = direction.filter(|value| !value.trim().is_empty());
    let raw_sha = direction_sha.filter(|value| !value.trim().is_empty());
    match (raw_dir, raw_sha) {
        (Some(dir_text), Some(sha_text)) => {
            let dir = bounded_direction(dir_text, "direction")?;
            let sha = sha_text.trim();
            if !is_valid_sha256_hex(sha) {
                return Err(DomainError::BadRequest(
                    "direction_sha256 must be a lowercase 64-character hex digest".into(),
                ));
            }
            let computed = direction_sha256(&dir);
            if computed != sha {
                return Err(DomainError::BadRequest(
                    "direction_sha256 does not match direction".into(),
                ));
            }
            Ok((Some(dir), computed))
        }
        (Some(dir_text), None) => {
            let dir = bounded_direction(dir_text, "direction")?;
            let computed = direction_sha256(&dir);
            Ok((Some(dir), computed))
        }
        (None, Some(sha_text)) => {
            let sha = sha_text.trim();
            if !is_valid_sha256_hex(sha) {
                return Err(DomainError::BadRequest(
                    "direction_sha256 must be a lowercase 64-character hex digest".into(),
                ));
            }
            Ok((None, sha.to_string()))
        }
        (None, None) => Err(DomainError::BadRequest(
            "direction or direction_sha256 is required".into(),
        )),
    }
}

/// Mirrors the MCP `agent_id` ownership convention: a member may use its own
/// id or an instance id prefixed with `<member>:` followed by a non-empty slot.
pub(crate) fn instance_belongs_to_member(member: &str, instance_id: &str) -> bool {
    if instance_id == member {
        return true;
    }
    instance_id
        .strip_prefix(member)
        .and_then(|rest| rest.strip_prefix(':'))
        .is_some_and(|slot| !slot.trim().is_empty())
}

pub(crate) fn bounded_id(
    value: &str,
    field: &str,
    max_bytes: usize,
) -> Result<String, DomainError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(DomainError::BadRequest(format!("{field} is required")));
    }
    if trimmed.len() > max_bytes {
        return Err(DomainError::BadRequest(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || is_unsafe_invisible_char(c))
    {
        return Err(DomainError::BadRequest(format!(
            "{field} contains control or invisible characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn bounded_direction(value: &str, field: &str) -> Result<String, DomainError> {
    let normalized = normalize_direction(value);
    if normalized.is_empty() {
        return Err(DomainError::BadRequest(format!("{field} is required")));
    }
    if normalized.chars().count() > CLOSEOUT_DIRECTION_MAX_CHARS {
        return Err(DomainError::BadRequest(format!(
            "{field} exceeds {CLOSEOUT_DIRECTION_MAX_CHARS} characters"
        )));
    }
    if normalized.len() > CLOSEOUT_DIRECTION_MAX_BYTES {
        return Err(DomainError::BadRequest(format!(
            "{field} exceeds {CLOSEOUT_DIRECTION_MAX_BYTES} bytes"
        )));
    }
    if normalized
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(DomainError::BadRequest(format!(
            "{field} contains control characters"
        )));
    }
    Ok(normalized)
}

pub(crate) fn bounded_note(
    value: &str,
    field: &str,
    max_bytes: usize,
) -> Result<String, DomainError> {
    let normalized = value.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.len() > max_bytes {
        return Err(DomainError::BadRequest(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    if trimmed
        .chars()
        .any(|c| (c.is_control() && c != '\n' && c != '\t') || is_unsafe_invisible_char(c))
    {
        return Err(DomainError::BadRequest(format!(
            "{field} contains control or invisible characters"
        )));
    }
    if contains_proofmesh_secret(trimmed) {
        return Err(DomainError::BadRequest(format!(
            "{field} must not contain ProofMesh credentials"
        )));
    }
    Ok(trimmed.to_string())
}
