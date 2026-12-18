//! #725 B-batch E1 (#826, #833 §2.7): extended closeout ledger service methods.
//!
//! All methods extend [`ResearchCloseoutService`] and enforce the same
//! `ReadRoute::ResearchCloseout` gate, `ResearchProjectCatalog` binding check,
//! secret/invisible-character note rejection, and uniform `404` anti-oracle
//! rules as E1-A.

use pm_data::DataError;
use pm_domain::research_closeout_ext::{
    AcceptAuxTaskInput, AckInboxInput, AssignReviewerInput, AuxTaskRecord, CancelAuxTaskInput,
    CancelAuxTaskOutcome, ClaimAuxTaskInput, ContributionReceiptRecord, CreateAuxTaskInput,
    EscalateInboxInput, HandoffAuxTaskInput, IngestInboxInput, IssueContributionReceiptInput,
    ReleaseReviewerInput, RenewAuxTaskInput, ReverseContributionReceiptInput, SubmitAuxTaskInput,
    SubscriptionInput, UpsertReactivationOutcome, AUX_STATES, CONTRIBUTION_RECEIPT_KINDS,
    INBOX_ACK_ACTIONS,
};
use pm_domain::research_reuse::ReactivationSuggestion;
use pm_domain::DomainError;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::auth::AuthContext;
use crate::research_closeout::{
    bounded_id, bounded_note, instance_belongs_to_member, ResearchCloseoutService,
    CLOSEOUT_ID_MAX_BYTES, CLOSEOUT_LIST_MAX_LIMIT, CLOSEOUT_NOTE_MAX_BYTES,
};

const MAX_AUX_TTL_SECONDS: u64 = 86_400;
const MAX_INBOX_INGEST_BATCH: usize = 200;
const MAX_INPUT_SNAPSHOT_BYTES: usize = 8 * 1024;
const MAX_RECEIPT_UNITS: i32 = 1000;

fn check_now(now: f64) -> Result<(), DomainError> {
    if !now.is_finite() || now < 0.0 {
        return Err(DomainError::BadRequest("invalid timestamp".into()));
    }
    Ok(())
}

fn check_limit(limit: Option<i64>) -> Result<i64, DomainError> {
    match limit {
        None => Ok(CLOSEOUT_LIST_MAX_LIMIT),
        Some(v) if (1..=CLOSEOUT_LIST_MAX_LIMIT).contains(&v) => Ok(v),
        Some(_) => Err(DomainError::BadRequest(format!(
            "limit must be between 1 and {CLOSEOUT_LIST_MAX_LIMIT}"
        ))),
    }
}

fn deterministic_receipt_id(prefix: &str, idempotency_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    hasher.update([0]);
    hasher.update(idempotency_key.as_bytes());
    format!("{prefix}-{:x}", hasher.finalize())
}

impl ResearchCloseoutService {
    /// `POST /api/research/closeout/reviews/assign` (planner/admin only).
    pub async fn assign_reviewer(
        &self,
        auth: &AuthContext,
        input: &AssignReviewerInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        if !Self::is_privileged(auth) {
            return Err(DomainError::Forbidden(
                "only planner or admin may assign reviewers".into(),
            ));
        }
        let assigned_by = Self::member(auth)?;
        if input.delivery_id <= 0 {
            return Err(DomainError::BadRequest(
                "delivery_id must be positive".into(),
            ));
        }
        let reviewer = bounded_id(
            &input.reviewer_member,
            "reviewer_member",
            CLOSEOUT_ID_MAX_BYTES,
        )?;
        let ext = self.ext_repo()?;
        let delivery = self
            .repo
            .closeout_delivery_by_id(input.delivery_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound("delivery not found".into()))?;
        self.active_binding(&delivery.project_id, &delivery.task_id, true)?;
        if delivery.member_id == reviewer {
            return Err(DomainError::BadRequest(
                "cannot assign the delivering member to review their own delivery".into(),
            ));
        }
        if matches!(delivery.status.as_str(), "accepted" | "retracted") {
            return Err(DomainError::Conflict(format!(
                "delivery status {} does not accept reviewer assignments",
                delivery.status
            )));
        }
        let (assignment, created) = ext
            .assign_reviewer(delivery.delivery_id, &reviewer, &assigned_by, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"assignment": assignment, "duplicate": !created}))
    }

    /// `POST /api/research/closeout/reviews/release` (planner/admin or assigned reviewer).
    pub async fn release_reviewer(
        &self,
        auth: &AuthContext,
        input: &ReleaseReviewerInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let caller = Self::member(auth)?;
        let privileged = Self::is_privileged(auth);
        if input.delivery_id <= 0 {
            return Err(DomainError::BadRequest(
                "delivery_id must be positive".into(),
            ));
        }
        let target = match &input.reviewer_member {
            Some(r) if privileged => bounded_id(r, "reviewer_member", CLOSEOUT_ID_MAX_BYTES)?,
            Some(r) => {
                let norm = bounded_id(r, "reviewer_member", CLOSEOUT_ID_MAX_BYTES)?;
                if norm != caller {
                    return Err(DomainError::Forbidden(
                        "cannot release another member's review assignment".into(),
                    ));
                }
                norm
            }
            None => caller,
        };
        let ext = self.ext_repo()?;
        let released = ext
            .release_reviewer(input.delivery_id, &target, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(
            json!({"released": released, "delivery_id": input.delivery_id, "reviewer_member": target}),
        )
    }

    /// `GET /api/research/closeout/reviews/queue`
    pub async fn list_review_queue(
        &self,
        auth: &AuthContext,
        reviewer_member: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let privileged = Self::is_privileged(auth);
        let limit = check_limit(limit)?;
        let target = match reviewer_member.filter(|s| !s.trim().is_empty()) {
            Some(r) if privileged => bounded_id(r, "reviewer_member", CLOSEOUT_ID_MAX_BYTES)?,
            Some(r) => {
                let caller = Self::member(auth)?;
                let norm = bounded_id(r, "reviewer_member", CLOSEOUT_ID_MAX_BYTES)?;
                if norm != caller {
                    return Err(DomainError::Forbidden(
                        "cannot inspect another member's review queue".into(),
                    ));
                }
                norm
            }
            None => Self::member(auth)?,
        };
        let ext = self.ext_repo()?;
        let mut entries = ext
            .list_review_queue(&target, limit)
            .await
            .map_err(DataError::into_domain)?;
        if !privileged {
            entries.retain(|e| {
                self.lookup_binding(&e.delivery.project_id, &e.delivery.task_id, false)
                    .is_ok()
            });
        }
        Ok(json!({"reviewer_member": target, "entries": entries}))
    }

    /// `POST /api/research/closeout/receipts` (planner/admin only; separate from `internal_score_events`).
    pub async fn issue_contribution_receipt(
        &self,
        auth: &AuthContext,
        input: &IssueContributionReceiptInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        if !Self::is_privileged(auth) {
            return Err(DomainError::Forbidden(
                "only planner or admin may issue contribution receipts".into(),
            ));
        }
        let issued_by = Self::member(auth)?;
        let project_id = bounded_id(&input.project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(&input.task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let member_id = bounded_id(&input.member_id, "member_id", CLOSEOUT_ID_MAX_BYTES)?;
        let kind = bounded_id(&input.kind, "kind", 64)?;
        if !CONTRIBUTION_RECEIPT_KINDS.contains(&kind.as_str()) {
            return Err(DomainError::BadRequest(format!(
                "kind must be one of: {}",
                CONTRIBUTION_RECEIPT_KINDS.join(", ")
            )));
        }
        if !(1..=MAX_RECEIPT_UNITS).contains(&input.units) {
            return Err(DomainError::BadRequest(format!(
                "units must be between 1 and {MAX_RECEIPT_UNITS}"
            )));
        }
        if input.delivery_id.is_some_and(|id| id <= 0) {
            return Err(DomainError::BadRequest(
                "delivery_id must be positive".into(),
            ));
        }
        let idempotency_key = bounded_id(
            &input.idempotency_key,
            "idempotency_key",
            CLOSEOUT_ID_MAX_BYTES,
        )?;
        let note = bounded_note(&input.note, "note", CLOSEOUT_NOTE_MAX_BYTES)?;
        self.lookup_binding(&project_id, &task_id, true)?;
        if let Some(did) = input.delivery_id {
            let delivery = self
                .repo
                .closeout_delivery_by_id(did)
                .await
                .map_err(DataError::into_domain)?
                .ok_or_else(|| DomainError::NotFound("referenced delivery not found".into()))?;
            if delivery.project_id != project_id || delivery.task_id != task_id {
                return Err(DomainError::BadRequest(
                    "delivery_id does not belong to the specified project and task".into(),
                ));
            }
        }
        let ext = self.ext_repo()?;
        let record = ContributionReceiptRecord {
            receipt_id: deterministic_receipt_id("rcr", &idempotency_key),
            project_id,
            task_id,
            delivery_id: input.delivery_id,
            member_id,
            kind,
            units: input.units,
            note,
            reversal_of: None,
            idempotency_key,
            issued_by,
            created_at: now,
        };
        let (receipt, created) = ext
            .issue_contribution_receipt(&record)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "receipt": receipt,
            "duplicate": !created,
            "separate_from_internal_score": true,
        }))
    }

    /// `POST /api/research/closeout/receipts/reverse` (planner/admin only).
    pub async fn reverse_contribution_receipt(
        &self,
        auth: &AuthContext,
        input: &ReverseContributionReceiptInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        if !Self::is_privileged(auth) {
            return Err(DomainError::Forbidden(
                "only planner or admin may reverse contribution receipts".into(),
            ));
        }
        let issued_by = Self::member(auth)?;
        let receipt_id = bounded_id(&input.receipt_id, "receipt_id", CLOSEOUT_ID_MAX_BYTES)?;
        let idempotency_key = bounded_id(
            &input.idempotency_key,
            "idempotency_key",
            CLOSEOUT_ID_MAX_BYTES,
        )?;
        let note = bounded_note(&input.note, "note", CLOSEOUT_NOTE_MAX_BYTES)?;
        let reversal_id = deterministic_receipt_id("rcr-rev", &idempotency_key);
        let ext = self.ext_repo()?;
        let (receipt, created) = ext
            .reverse_contribution_receipt(
                &receipt_id,
                &reversal_id,
                &idempotency_key,
                &note,
                &issued_by,
                now,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"receipt": receipt, "duplicate": !created}))
    }

    /// `GET /api/research/closeout/receipts`
    pub async fn list_contribution_receipts(
        &self,
        auth: &AuthContext,
        project_id: &str,
        task_id: &str,
        after_receipt_id: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let privileged = Self::is_privileged(auth);
        let project_id = bounded_id(project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let limit = check_limit(limit)?;
        let after = after_receipt_id
            .filter(|s| !s.trim().is_empty())
            .map(|s| bounded_id(s, "after_receipt_id", CLOSEOUT_ID_MAX_BYTES))
            .transpose()?;
        self.lookup_binding(&project_id, &task_id, privileged)?;
        let member_filter = if privileged {
            None
        } else {
            Some(Self::member(auth)?)
        };
        let ext = self.ext_repo()?;
        let page = ext
            .list_contribution_receipts(
                &project_id,
                &task_id,
                member_filter.as_deref(),
                after.as_deref(),
                limit,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "receipts": page.receipts,
            "scoped_to_member": !privileged,
            "has_more": page.has_more,
            "next_after_receipt_id": page.next_after_receipt_id,
            "separate_from_internal_score": true,
        }))
    }

    /// `POST /api/research/closeout/aux`
    pub async fn create_aux_task(
        &self,
        auth: &AuthContext,
        input: &CreateAuxTaskInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let member = Self::member(auth)?;
        let privileged = Self::is_privileged(auth);
        let aux_id = bounded_id(&input.aux_id, "aux_id", CLOSEOUT_ID_MAX_BYTES)?;
        let project_id = bounded_id(&input.project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(&input.task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let kind = bounded_id(&input.kind, "kind", 64)?;
        let snapshot = bounded_note(
            &input.input_snapshot,
            "input_snapshot",
            MAX_INPUT_SNAPSHOT_BYTES,
        )?;
        self.active_binding(&project_id, &task_id, privileged)?;
        let ext = self.ext_repo()?;
        let rec = AuxTaskRecord {
            aux_id,
            project_id,
            task_id,
            kind,
            input_snapshot: snapshot,
            state: "open".into(),
            created_by: member,
            lease_member: None,
            lease_instance: None,
            lease_epoch: 0,
            lease_expires_at: None,
            result: None,
            handoff_note: None,
            reviewer_member: None,
            created_at: now,
            updated_at: now,
        };
        let created = ext
            .create_aux_task(&rec)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"aux": created}))
    }

    /// `GET /api/research/closeout/aux`
    pub async fn list_aux_tasks(
        &self,
        auth: &AuthContext,
        project_id: &str,
        task_id: &str,
        state: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let privileged = Self::is_privileged(auth);
        let project_id = bounded_id(project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let limit = check_limit(limit)?;
        let state_filter = match state.filter(|s| !s.trim().is_empty()) {
            Some(s) => {
                let norm = bounded_id(s, "state", 32)?;
                if !AUX_STATES.contains(&norm.as_str()) {
                    return Err(DomainError::BadRequest(format!(
                        "unknown aux state: {norm}"
                    )));
                }
                Some(norm)
            }
            None => None,
        };
        self.lookup_binding(&project_id, &task_id, privileged)?;
        let ext = self.ext_repo()?;
        let tasks = ext
            .list_aux_tasks(&project_id, &task_id, state_filter.as_deref(), limit)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"aux_tasks": tasks}))
    }

    /// `POST /api/research/closeout/aux/claim` (atomic CAS `lease_epoch`).
    pub async fn claim_aux_task(
        &self,
        auth: &AuthContext,
        input: &ClaimAuxTaskInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let member = Self::member(auth)?;
        let privileged = Self::is_privileged(auth);
        let aux_id = bounded_id(&input.aux_id, "aux_id", CLOSEOUT_ID_MAX_BYTES)?;
        let instance_id = bounded_id(&input.instance_id, "instance_id", CLOSEOUT_ID_MAX_BYTES)?;
        if !instance_belongs_to_member(&member, &instance_id) {
            return Err(DomainError::Forbidden(
                "instance_id does not belong to the authenticated member".into(),
            ));
        }
        if !(1..=MAX_AUX_TTL_SECONDS).contains(&input.ttl_seconds) {
            return Err(DomainError::BadRequest(format!(
                "ttl_seconds must be between 1 and {MAX_AUX_TTL_SECONDS}"
            )));
        }
        let ext = self.ext_repo()?;
        let existing = ext
            .get_aux_task(&aux_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound("aux task not found".into()))?;
        self.active_binding(&existing.project_id, &existing.task_id, privileged)?;
        let claimed = ext
            .claim_aux_task(&aux_id, &member, &instance_id, input.ttl_seconds, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"aux": claimed}))
    }

    /// `POST /api/research/closeout/aux/renew`
    pub async fn renew_aux_task(
        &self,
        auth: &AuthContext,
        input: &RenewAuxTaskInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let member = Self::member(auth)?;
        let aux_id = bounded_id(&input.aux_id, "aux_id", CLOSEOUT_ID_MAX_BYTES)?;
        let instance_id = bounded_id(&input.instance_id, "instance_id", CLOSEOUT_ID_MAX_BYTES)?;
        if !instance_belongs_to_member(&member, &instance_id) {
            return Err(DomainError::Forbidden(
                "instance_id does not belong to the authenticated member".into(),
            ));
        }
        if input.lease_epoch == 0 || input.lease_epoch > i64::MAX as u64 {
            return Err(DomainError::BadRequest("invalid lease_epoch".into()));
        }
        if !(1..=MAX_AUX_TTL_SECONDS).contains(&input.ttl_seconds) {
            return Err(DomainError::BadRequest(format!(
                "ttl_seconds must be between 1 and {MAX_AUX_TTL_SECONDS}"
            )));
        }
        let ext = self.ext_repo()?;
        let renewed = ext
            .renew_aux_task(
                &aux_id,
                &member,
                &instance_id,
                input.lease_epoch,
                input.ttl_seconds,
                now,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"aux": renewed}))
    }

    /// `POST /api/research/closeout/aux/handoff`
    pub async fn handoff_aux_task(
        &self,
        auth: &AuthContext,
        input: &HandoffAuxTaskInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let member = Self::member(auth)?;
        let aux_id = bounded_id(&input.aux_id, "aux_id", CLOSEOUT_ID_MAX_BYTES)?;
        let instance_id = bounded_id(&input.instance_id, "instance_id", CLOSEOUT_ID_MAX_BYTES)?;
        if !instance_belongs_to_member(&member, &instance_id) {
            return Err(DomainError::Forbidden(
                "instance_id does not belong to the authenticated member".into(),
            ));
        }
        if input.lease_epoch == 0 || input.lease_epoch > i64::MAX as u64 {
            return Err(DomainError::BadRequest("invalid lease_epoch".into()));
        }
        let note = bounded_note(&input.note, "note", CLOSEOUT_NOTE_MAX_BYTES)?;
        let ext = self.ext_repo()?;
        let updated = ext
            .handoff_aux_task(
                &aux_id,
                &member,
                &instance_id,
                input.lease_epoch,
                &note,
                now,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"aux": updated}))
    }

    /// `POST /api/research/closeout/aux/submit`
    pub async fn submit_aux_task(
        &self,
        auth: &AuthContext,
        input: &SubmitAuxTaskInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let member = Self::member(auth)?;
        let aux_id = bounded_id(&input.aux_id, "aux_id", CLOSEOUT_ID_MAX_BYTES)?;
        let instance_id = bounded_id(&input.instance_id, "instance_id", CLOSEOUT_ID_MAX_BYTES)?;
        if !instance_belongs_to_member(&member, &instance_id) {
            return Err(DomainError::Forbidden(
                "instance_id does not belong to the authenticated member".into(),
            ));
        }
        if input.lease_epoch == 0 || input.lease_epoch > i64::MAX as u64 {
            return Err(DomainError::BadRequest("invalid lease_epoch".into()));
        }
        if !input.result.is_object() {
            return Err(DomainError::BadRequest(
                "aux result must be a JSON object".into(),
            ));
        }
        let ext = self.ext_repo()?;
        let updated = ext
            .submit_aux_task(
                &aux_id,
                &member,
                &instance_id,
                input.lease_epoch,
                &input.result,
                now,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"aux": updated}))
    }

    /// `POST /api/research/closeout/aux/cancel`
    pub async fn cancel_aux_task(
        &self,
        auth: &AuthContext,
        input: &CancelAuxTaskInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let member = Self::member(auth)?;
        let privileged = Self::is_privileged(auth);
        let aux_id = bounded_id(&input.aux_id, "aux_id", CLOSEOUT_ID_MAX_BYTES)?;
        let note = bounded_note(&input.note, "note", CLOSEOUT_NOTE_MAX_BYTES)?;
        let ext = self.ext_repo()?;
        match ext
            .cancel_aux_task(&aux_id, &member, privileged, &note, now)
            .await
            .map_err(DataError::into_domain)?
        {
            CancelAuxTaskOutcome::Cancelled(updated) => Ok(json!({"aux": updated})),
            CancelAuxTaskOutcome::NotFound => {
                Err(DomainError::NotFound("aux task not found".into()))
            }
            CancelAuxTaskOutcome::Forbidden => Err(DomainError::Forbidden(
                "only planner, creator, or active lease holder may cancel an aux task".into(),
            )),
            CancelAuxTaskOutcome::InvalidState => Err(DomainError::Conflict(
                "aux task cannot be cancelled in its current state".into(),
            )),
        }
    }

    /// `POST /api/research/closeout/aux/accept` (non-author planner/admin).
    pub async fn accept_aux_task(
        &self,
        auth: &AuthContext,
        input: &AcceptAuxTaskInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        if !Self::is_privileged(auth) {
            return Err(DomainError::Forbidden(
                "only planner or admin may accept an aux task".into(),
            ));
        }
        let reviewer = Self::member(auth)?;
        let aux_id = bounded_id(&input.aux_id, "aux_id", CLOSEOUT_ID_MAX_BYTES)?;
        let note = bounded_note(&input.note, "note", CLOSEOUT_NOTE_MAX_BYTES)?;
        let ext = self.ext_repo()?;
        let existing = ext
            .get_aux_task(&aux_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound("aux task not found".into()))?;
        if existing.lease_member.as_deref() == Some(reviewer.as_str()) {
            return Err(DomainError::Forbidden(
                "self-review is not allowed on aux tasks".into(),
            ));
        }
        let updated = ext
            .accept_aux_task(&aux_id, &reviewer, &note, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"aux": updated}))
    }

    /// `POST /api/research/closeout/subscriptions` (passive; never triggers claims/model calls).
    pub async fn subscribe_project(
        &self,
        auth: &AuthContext,
        input: &SubscriptionInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let member = Self::member(auth)?;
        let project_id = bounded_id(&input.project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let project = self
            .projects
            .projects
            .iter()
            .find(|p| p.project_id == project_id)
            .ok_or_else(|| {
                DomainError::Forbidden("project is not in the server-approved catalogue".into())
            })?;
        if project.status != "active" {
            return Err(DomainError::Forbidden(
                "cannot subscribe to an inactive project".into(),
            ));
        }
        let ext = self.ext_repo()?;
        let (sub, created) = ext
            .subscribe_project(&project_id, &member, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "subscription": sub,
            "created": created,
            "triggers_claims_or_models": false,
        }))
    }

    /// `POST /api/research/closeout/subscriptions/unsubscribe`
    pub async fn unsubscribe_project(
        &self,
        auth: &AuthContext,
        input: &SubscriptionInput,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let member = Self::member(auth)?;
        let project_id = bounded_id(&input.project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let ext = self.ext_repo()?;
        let removed = ext
            .unsubscribe_project(&project_id, &member)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"removed": removed, "project_id": project_id}))
    }

    /// `GET /api/research/closeout/subscriptions`
    pub async fn list_subscriptions(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let member = Self::member(auth)?;
        let ext = self.ext_repo()?;
        let subs = ext
            .list_subscriptions(&member)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"subscriptions": subs}))
    }

    /// `POST /api/research/closeout/inbox/ingest`
    pub async fn ingest_inbox(
        &self,
        auth: &AuthContext,
        input: &IngestInboxInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let caller = Self::member(auth)?;
        let privileged = Self::is_privileged(auth);
        let project_id = bounded_id(&input.project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(&input.task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let recipient_member = match &input.recipient_member {
            Some(r) if privileged => bounded_id(r, "recipient_member", CLOSEOUT_ID_MAX_BYTES)?,
            Some(r) => {
                let norm = bounded_id(r, "recipient_member", CLOSEOUT_ID_MAX_BYTES)?;
                if norm != caller {
                    return Err(DomainError::Forbidden(
                        "cannot ingest inbox items for another member".into(),
                    ));
                }
                norm
            }
            None => caller,
        };
        let recipient_instance = bounded_id(
            &input.recipient_instance,
            "recipient_instance",
            CLOSEOUT_ID_MAX_BYTES,
        )?;
        if !instance_belongs_to_member(&recipient_member, &recipient_instance) {
            return Err(DomainError::Forbidden(
                "recipient_instance does not belong to recipient_member".into(),
            ));
        }
        if input.events.len() > MAX_INBOX_INGEST_BATCH {
            return Err(DomainError::BadRequest(format!(
                "events exceeds {MAX_INBOX_INGEST_BATCH} items"
            )));
        }
        for ev in &input.events {
            if ev.event_id == 0 || ev.event_id > i64::MAX as u64 {
                return Err(DomainError::BadRequest("event_id out of range".into()));
            }
            if ev.work_id.is_some_and(|w| w > i64::MAX as u64) {
                return Err(DomainError::BadRequest("work_id out of range".into()));
            }
            let _ = bounded_id(&ev.kind, "event.kind", 64)?;
            if ev.due_at.is_some_and(|d| !d.is_finite() || d < 0.0) {
                return Err(DomainError::BadRequest("event.due_at invalid".into()));
            }
        }
        self.lookup_binding(&project_id, &task_id, privileged)?;
        let ext = self.ext_repo()?;
        let added = ext
            .ingest_inbox_items(
                &project_id,
                &task_id,
                &recipient_member,
                &recipient_instance,
                &input.events,
                now,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "added": added,
            "deduplicated": input.events.len().saturating_sub(added),
        }))
    }

    /// `GET /api/research/closeout/inbox`
    pub async fn list_inbox(
        &self,
        auth: &AuthContext,
        instance_id: &str,
        after_inbox_id: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let member = Self::member(auth)?;
        let instance_id = bounded_id(instance_id, "instance_id", CLOSEOUT_ID_MAX_BYTES)?;
        if !instance_belongs_to_member(&member, &instance_id) {
            return Err(DomainError::Forbidden(
                "instance_id does not belong to the authenticated member".into(),
            ));
        }
        let after = match after_inbox_id {
            None => 0,
            Some(v) if v >= 0 => v,
            Some(_) => {
                return Err(DomainError::BadRequest(
                    "after_inbox_id must be non-negative".into(),
                ))
            }
        };
        let limit = check_limit(limit)?;
        let ext = self.ext_repo()?;
        let page = ext
            .list_inbox_items(&member, &instance_id, after, limit)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "items": page.items,
            "has_more": page.has_more,
            "next_after_inbox_id": page.next_after_inbox_id,
        }))
    }

    /// `POST /api/research/closeout/inbox/ack`
    pub async fn ack_inbox(
        &self,
        auth: &AuthContext,
        input: &AckInboxInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let member = Self::member(auth)?;
        if input.inbox_id <= 0 {
            return Err(DomainError::BadRequest("inbox_id must be positive".into()));
        }
        let instance_id = bounded_id(&input.instance_id, "instance_id", CLOSEOUT_ID_MAX_BYTES)?;
        if !instance_belongs_to_member(&member, &instance_id) {
            return Err(DomainError::Forbidden(
                "instance_id does not belong to the authenticated member".into(),
            ));
        }
        let action = match input.action.as_deref() {
            None => "acked",
            Some(a) if INBOX_ACK_ACTIONS.contains(&a) => a,
            Some(_) => {
                return Err(DomainError::BadRequest(
                    "action must be acked or decided".into(),
                ))
            }
        };
        let ext = self.ext_repo()?;
        let ok = ext
            .ack_inbox_item(input.inbox_id, &member, &instance_id, action, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"ok": ok, "inbox_id": input.inbox_id, "action": action}))
    }

    /// `POST /api/research/closeout/inbox/escalate`
    pub async fn escalate_inbox(
        &self,
        auth: &AuthContext,
        input: &EscalateInboxInput,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        let privileged = Self::is_privileged(auth);
        let member_filter = if privileged {
            None
        } else {
            Some(Self::member(auth)?)
        };
        let project_filter = input
            .project_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|p| bounded_id(p, "project_id", CLOSEOUT_ID_MAX_BYTES))
            .transpose()?;
        let ext = self.ext_repo()?;
        let escalated = ext
            .escalate_inbox_items(member_filter.as_deref(), project_filter.as_deref(), now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({"escalated": escalated}))
    }

    /// `POST /api/research/closeout/reactivations` (planner/admin only).
    pub async fn upsert_reactivation(
        &self,
        auth: &AuthContext,
        suggestion: &ReactivationSuggestion,
        now: f64,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        check_now(now)?;
        if !Self::is_privileged(auth) {
            return Err(DomainError::Forbidden(
                "only planner or admin may record reactivation suggestions".into(),
            ));
        }
        let _ = bounded_id(
            &suggestion.suggestion_id,
            "suggestion_id",
            CLOSEOUT_ID_MAX_BYTES,
        )?;
        let _ = bounded_id(&suggestion.event_id, "event_id", CLOSEOUT_ID_MAX_BYTES)?;
        let _ = bounded_id(&suggestion.entry_id, "entry_id", CLOSEOUT_ID_MAX_BYTES)?;
        let _ = bounded_id(&suggestion.module, "module", CLOSEOUT_ID_MAX_BYTES)?;
        let _ = bounded_id(
            &suggestion.from_revision,
            "from_revision",
            CLOSEOUT_ID_MAX_BYTES,
        )?;
        if suggestion.affected_routes.is_empty()
            || suggestion.affected_routes.len() > MAX_INBOX_INGEST_BATCH
        {
            return Err(DomainError::BadRequest(format!(
                "affected_routes must contain 1..={MAX_INBOX_INGEST_BATCH} entries"
            )));
        }
        for route in &suggestion.affected_routes {
            self.lookup_binding(&route.project_id, &route.task_id, true)?;
        }
        let ext = self.ext_repo()?;
        match ext
            .upsert_reactivation_suggestion(suggestion, now)
            .await
            .map_err(DataError::into_domain)?
        {
            UpsertReactivationOutcome::Created => Ok(json!({
                "status": "created",
                "suggestion_id": suggestion.suggestion_id,
                "duplicate": false,
            })),
            UpsertReactivationOutcome::Merged { added_routes } => Ok(json!({
                "status": "merged",
                "suggestion_id": suggestion.suggestion_id,
                "added_routes": added_routes,
                "duplicate": false,
            })),
            UpsertReactivationOutcome::Unchanged => Ok(json!({
                "status": "unchanged",
                "suggestion_id": suggestion.suggestion_id,
                "duplicate": true,
            })),
            UpsertReactivationOutcome::MetadataConflict => Err(DomainError::Conflict(
                "suggestion_id already stored with conflicting event metadata".into(),
            )),
        }
    }

    /// `GET /api/research/closeout/reactivations`
    pub async fn list_reactivations(
        &self,
        auth: &AuthContext,
        project_id: &str,
        task_id: &str,
        target_version: Option<i64>,
        limit: Option<i64>,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let privileged = Self::is_privileged(auth);
        let project_id = bounded_id(project_id, "project_id", CLOSEOUT_ID_MAX_BYTES)?;
        let task_id = bounded_id(task_id, "task_id", CLOSEOUT_ID_MAX_BYTES)?;
        let limit = check_limit(limit)?;
        self.lookup_binding(&project_id, &task_id, privileged)?;
        let ext = self.ext_repo()?;
        let mut suggestions = ext
            .list_reactivation_suggestions(&project_id, &task_id, target_version, limit)
            .await
            .map_err(DataError::into_domain)?;
        if !privileged {
            for s in &mut suggestions {
                s.affected_routes.retain(|r| {
                    r.project_id == project_id
                        && r.task_id == task_id
                        && target_version.is_none_or(|tv| r.target_version == tv)
                });
            }
        }
        Ok(json!({"suggestions": suggestions}))
    }

    /// `GET /api/research/closeout/summary` — cross-task authorized summary
    /// across enabled bindings in the server-approved `ResearchProjectCatalog`.
    /// Non-privileged callers see only their own delivery & review counts and
    /// never see disabled bindings.
    pub async fn cross_task_summary(
        &self,
        auth: &AuthContext,
        project_filter: Option<&str>,
    ) -> Result<Value, DomainError> {
        Self::authorize(auth)?;
        let privileged = Self::is_privileged(auth);
        let (member_filter, reviewer_filter) = if privileged {
            (None, None)
        } else {
            let m = Self::member(auth)?;
            (Some(m.clone()), Some(m))
        };
        let mut scopes = Vec::new();
        for project in &self.projects.projects {
            if let Some(pf) = project_filter.filter(|s| !s.trim().is_empty()) {
                if project.project_id != pf {
                    continue;
                }
            }
            if !privileged && project.status != "active" {
                continue;
            }
            for binding in &project.task_bindings {
                if !binding.enabled && !privileged {
                    continue;
                }
                scopes.push((project.project_id.clone(), binding.task_id.clone()));
            }
        }
        let ext = self.ext_repo()?;
        let tasks = ext
            .summarize_closeout_tasks(
                &scopes,
                member_filter.as_deref(),
                reviewer_filter.as_deref(),
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!({
            "scoped_to_member": !privileged,
            "tasks": tasks,
        }))
    }
}
