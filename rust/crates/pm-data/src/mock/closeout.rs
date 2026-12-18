//! #725 B-batch E1 (#826, #833): in-memory closeout delivery ledger for zero-DB
//! tests. Mirrors the PostgreSQL repository semantics under a single mutex:
//! atomic authority & backfill verification, `event_ids` attribution/kind check,
//! fingerprint deduplication, keyset pagination, conditional transitions with
//! `review_version` increments, and same-snapshot event readback.

use crate::{DataError, ResearchCloseoutExtendedRepository, ResearchCloseoutRepository};
use async_trait::async_trait;
use pm_domain::research_closeout::{
    delivery_blocker_reason, direction_sha256, normalize_direction, normalize_event_ids,
    same_receipt_content, CloseoutDeliveryAuthorityCheck, CloseoutDeliveryBlockerQuery,
    CloseoutDeliveryEventRecord, CloseoutDeliveryPage, CloseoutDeliveryRecord, CloseoutWorkEvent,
    CloseoutWorkOrder, RecordCloseoutDeliveryOutcome, ALLOWED_PRODUCER_EVENT_KINDS,
    DELIVERY_BLOCKING_STATUSES, HANDOFF_BACKFILL_EVENT_KINDS,
};
use pm_domain::research_closeout_ext::{
    AuxTaskRecord, CancelAuxTaskOutcome, CloseoutTaskSummary, ContributionReceiptPage,
    ContributionReceiptRecord, InboxEventInput, InboxItemRecord, InboxPage,
    ProjectSubscriptionRecord, ReviewAssignmentRecord, ReviewQueueEntry, UpsertReactivationOutcome,
};
use pm_domain::research_reuse::{AffectedResearchRoute, ReactivationSuggestion};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

const MAX_LIST_LIMIT: i64 = 200;

#[derive(Default)]
pub struct MockResearchCloseoutState {
    deliveries: Vec<CloseoutDeliveryRecord>,
    events: Vec<CloseoutDeliveryEventRecord>,
    next_delivery_id: i64,
    next_event_id: i64,
    work_orders: Vec<CloseoutWorkOrder>,
    work_events: Vec<CloseoutWorkEvent>,
    /// `(task_id, node_id) -> parent_node_id` for subtree `node_scope` checks.
    node_parents: HashMap<(String, String), String>,
    assignments: Vec<ReviewAssignmentRecord>,
    next_assignment_id: i64,
    receipts: Vec<ContributionReceiptRecord>,
    aux_tasks: BTreeMap<String, AuxTaskRecord>,
    subscriptions: BTreeMap<(String, String), ProjectSubscriptionRecord>,
    inbox: Vec<InboxItemRecord>,
    next_inbox_id: i64,
    reactivations: BTreeMap<String, ReactivationSuggestion>,
}

/// In-memory `ResearchCloseoutRepository`.
#[derive(Clone, Default)]
pub struct MockResearchCloseoutRepo {
    state: Arc<Mutex<MockResearchCloseoutState>>,
}

impl MockResearchCloseoutRepo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn deliveries(&self) -> Vec<CloseoutDeliveryRecord> {
        let mut rows = self
            .state
            .lock()
            .expect("closeout mock lock")
            .deliveries
            .clone();
        rows.sort_by_key(|item| item.delivery_id);
        rows
    }

    /// Seed an authoritative exploration work-order row for delivery checks.
    pub fn seed_work_order(&self, order: CloseoutWorkOrder) {
        let mut state = self.state.lock().expect("closeout mock lock");
        state
            .work_orders
            .retain(|item| item.work_id != order.work_id);
        state.work_orders.push(order);
    }

    /// Seed one attributed `exploration_events` row.
    pub fn seed_work_event(&self, event: CloseoutWorkEvent) {
        let mut state = self.state.lock().expect("closeout mock lock");
        state
            .work_events
            .retain(|item| !(item.work_id == event.work_id && item.event_id == event.event_id));
        state.work_events.push(event);
    }

    /// Seed a parent link in `nodes` for subtree `node_scope` verification.
    pub fn seed_node_parent(&self, task_id: &str, node_id: &str, parent_node_id: &str) {
        self.state
            .lock()
            .expect("closeout mock lock")
            .node_parents
            .insert(
                (task_id.to_string(), node_id.to_string()),
                parent_node_id.to_string(),
            );
    }

    pub fn events(&self, delivery_id: i64) -> Vec<CloseoutDeliveryEventRecord> {
        let mut rows: Vec<_> = self
            .state
            .lock()
            .expect("closeout mock lock")
            .events
            .iter()
            .filter(|event| event.delivery_id == delivery_id)
            .cloned()
            .collect();
        rows.sort_by_key(|event| event.event_id);
        rows
    }
}

fn check_i64(value: u64, field: &str) -> Result<i64, DataError> {
    i64::try_from(value)
        .map_err(|_| DataError::Query(format!("{field} is out of the BIGINT range")))
}

fn receipt_matches(stored: &CloseoutDeliveryRecord, incoming: &CloseoutDeliveryRecord) -> bool {
    if same_receipt_content(stored, incoming) {
        return true;
    }
    let mut normalized_stored = stored.clone();
    normalized_stored.event_ids = normalize_event_ids(&stored.event_ids);
    same_receipt_content(&normalized_stored, incoming)
}

fn node_in_scope(
    parents: &HashMap<(String, String), String>,
    task_id: &str,
    node_id: &str,
    scope: &[String],
) -> bool {
    if scope.is_empty() {
        return true;
    }
    let mut current = node_id.to_string();
    let mut visited = HashSet::new();
    while visited.insert(current.clone()) {
        if scope.iter().any(|allowed| allowed == &current) {
            return true;
        }
        let Some(parent) = parents.get(&(task_id.to_string(), current)) else {
            break;
        };
        current = parent.clone();
    }
    false
}

#[async_trait]
impl ResearchCloseoutRepository for MockResearchCloseoutRepo {
    async fn record_closeout_delivery(
        &self,
        record: &CloseoutDeliveryRecord,
        submit_event: &CloseoutDeliveryEventRecord,
        check: &CloseoutDeliveryAuthorityCheck,
    ) -> Result<RecordCloseoutDeliveryOutcome, DataError> {
        let mut canonical = record.clone();
        canonical.direction = normalize_direction(&record.direction);
        canonical.direction_sha256 = direction_sha256(&canonical.direction);
        canonical.event_ids = normalize_event_ids(&record.event_ids);
        canonical.review_version = 0;

        let _ = check_i64(canonical.target_version, "target_version")?;
        let work_id_i64 = check_i64(canonical.work_id, "work_id")?;
        let _ = check_i64(canonical.epoch, "epoch")?;
        for &event_id in &canonical.event_ids {
            let _ = check_i64(event_id, "event_id")?;
        }

        let mut state = self.state.lock().expect("closeout mock lock");

        // 1) Idempotent replay.
        if let Some(existing) = state.deliveries.iter().find(|item| {
            item.work_id == canonical.work_id
                && item.epoch == canonical.epoch
                && item.member_id == canonical.member_id
        }) {
            let existing = existing.clone();
            return Ok(if receipt_matches(&existing, &canonical) {
                RecordCloseoutDeliveryOutcome::Stored {
                    delivery: existing,
                    created: false,
                }
            } else {
                RecordCloseoutDeliveryOutcome::ReceiptContentConflict
            });
        }

        // 2) Authoritative work-order check.
        let Some(order) = state
            .work_orders
            .iter()
            .find(|item| item.work_id == work_id_i64)
            .cloned()
        else {
            return Ok(RecordCloseoutDeliveryOutcome::WorkOrderNotFound);
        };
        if order.task_id != canonical.task_id {
            return Ok(RecordCloseoutDeliveryOutcome::TaskMismatch);
        }
        if order.version != canonical.target_version {
            return Ok(RecordCloseoutDeliveryOutcome::StaleVersion {
                current_version: order.version,
            });
        }
        if normalize_direction(&order.direction) != canonical.direction {
            return Ok(RecordCloseoutDeliveryOutcome::DirectionMismatch);
        }
        if !node_in_scope(
            &state.node_parents,
            &order.task_id,
            &order.node_id,
            &check.node_scope,
        ) {
            return Ok(RecordCloseoutDeliveryOutcome::NodeOutOfScope);
        }

        // 3) Active lease vs. verified post-handoff backfill.
        if canonical.epoch > order.epoch {
            return Ok(RecordCloseoutDeliveryOutcome::StaleEpoch {
                current_epoch: order.epoch,
            });
        }
        let active_lease = order.status == "LEASED"
            && order.epoch == canonical.epoch
            && order.operator.as_deref() == Some(canonical.member_id.as_str())
            && order.agent.as_deref() == Some(canonical.instance_id.as_str())
            && order
                .expires_at
                .is_some_and(|exp| exp.is_finite() && exp > check.now);

        if !active_lease {
            let revoked = state.work_events.iter().any(|ev| {
                ev.work_id == canonical.work_id
                    && ev.epoch == canonical.epoch
                    && ev.kind == "revoked"
            });
            if revoked {
                return Ok(RecordCloseoutDeliveryOutcome::AttemptRevoked);
            }
            let has_backfill = matches!(
                canonical.attempt_purpose.as_str(),
                "handover_recovery" | "recovered_handoff"
            ) && state.work_events.iter().any(|ev| {
                ev.work_id == canonical.work_id
                    && ev.epoch == canonical.epoch
                    && ev.operator == canonical.member_id
                    && ev.agent == canonical.instance_id
                    && canonical.event_ids.contains(&ev.event_id)
                    && HANDOFF_BACKFILL_EVENT_KINDS.contains(&ev.kind.as_str())
            });
            if !has_backfill {
                if order.epoch != canonical.epoch {
                    return Ok(RecordCloseoutDeliveryOutcome::StaleEpoch {
                        current_epoch: order.epoch,
                    });
                }
                if order.status == "LEASED" {
                    if order.operator.as_deref() != Some(canonical.member_id.as_str()) {
                        return Ok(RecordCloseoutDeliveryOutcome::LeaseNotHeld);
                    }
                    if order.agent.as_deref() != Some(canonical.instance_id.as_str()) {
                        return Ok(RecordCloseoutDeliveryOutcome::InstanceMismatch);
                    }
                    return Ok(RecordCloseoutDeliveryOutcome::LeaseExpired);
                }
                return Ok(RecordCloseoutDeliveryOutcome::LeaseStatusInvalid {
                    status: order.status,
                });
            }
        }

        // 4) Event attribution & producer-kind check.
        if !canonical.event_ids.is_empty() {
            let found: BTreeSet<u64> = state
                .work_events
                .iter()
                .filter(|ev| {
                    ev.work_id == canonical.work_id
                        && ev.epoch == canonical.epoch
                        && ev.operator == canonical.member_id
                        && ev.agent == canonical.instance_id
                        && ALLOWED_PRODUCER_EVENT_KINDS.contains(&ev.kind.as_str())
                })
                .map(|ev| ev.event_id)
                .collect();
            let missing: Vec<u64> = canonical
                .event_ids
                .iter()
                .copied()
                .filter(|id| !found.contains(id))
                .collect();
            if !missing.is_empty() {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidEvents {
                    missing_or_mismatched: missing,
                });
            }
        }

        // 5) Atomic fingerprint deduplication check.
        let mut active: Vec<CloseoutDeliveryRecord> = state
            .deliveries
            .iter()
            .filter(|item| {
                item.project_id == canonical.project_id
                    && item.task_id == canonical.task_id
                    && item.target_version == canonical.target_version
                    && item.direction_sha256 == canonical.direction_sha256
                    && item.direction == canonical.direction
                    && item.input_fingerprint == canonical.input_fingerprint
                    && DELIVERY_BLOCKING_STATUSES.contains(&item.status.as_str())
            })
            .cloned()
            .collect();
        active.sort_by_key(|item| item.delivery_id);
        let query = CloseoutDeliveryBlockerQuery {
            project_id: canonical.project_id.clone(),
            task_id: canonical.task_id.clone(),
            target_version: canonical.target_version,
            direction: Some(canonical.direction.clone()),
            direction_sha256: Some(canonical.direction_sha256.clone()),
            input_fingerprint: canonical.input_fingerprint.clone(),
            attempt_purpose: canonical.attempt_purpose.clone(),
            work_id: Some(canonical.work_id),
        };
        if let Some(reason) = delivery_blocker_reason(
            &active,
            &query,
            Some(&canonical.member_id),
            check.viewer_privileged,
        ) {
            return Ok(RecordCloseoutDeliveryOutcome::DuplicateBlocked { reason });
        }

        // 5a) Validate optional `supersedes_delivery_id`.
        if let Some(sup_id) = canonical.supersedes_delivery_id {
            if sup_id <= 0 {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidSupersedes {
                    reason: "supersedes_delivery_id must be positive".into(),
                });
            }
            let Some(sup) = state.deliveries.iter().find(|d| d.delivery_id == sup_id) else {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidSupersedes {
                    reason: "referenced prior delivery does not exist".into(),
                });
            };
            if sup.member_id != canonical.member_id
                || sup.project_id != canonical.project_id
                || sup.task_id != canonical.task_id
                || sup.direction_sha256 != canonical.direction_sha256
                || sup.direction != canonical.direction
            {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidSupersedes {
                    reason: "supersedes_delivery_id must match your own delivery for the same project, task and direction".into(),
                });
            }
            if !matches!(sup.status.as_str(), "repair" | "retracted") {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidSupersedes {
                    reason: format!(
                        "supersedes_delivery_id status {} is not repair or retracted",
                        sup.status
                    ),
                });
            }
        }

        // 6) Insert delivery + audit event.
        state.next_delivery_id += 1;
        let delivery_id = state.next_delivery_id;
        let mut stored = canonical;
        stored.delivery_id = delivery_id;
        state.deliveries.push(stored.clone());
        state.next_event_id += 1;
        let event_id = state.next_event_id;
        state.events.push(CloseoutDeliveryEventRecord {
            event_id,
            delivery_id,
            ..submit_event.clone()
        });
        Ok(RecordCloseoutDeliveryOutcome::Stored {
            delivery: stored,
            created: true,
        })
    }

    async fn closeout_delivery_by_attempt(
        &self,
        work_id: u64,
        epoch: u64,
        member_id: &str,
    ) -> Result<Option<CloseoutDeliveryRecord>, DataError> {
        let _ = check_i64(work_id, "work_id")?;
        let _ = check_i64(epoch, "epoch")?;
        let state = self.state.lock().expect("closeout mock lock");
        Ok(state
            .deliveries
            .iter()
            .find(|item| {
                item.work_id == work_id && item.epoch == epoch && item.member_id == member_id
            })
            .cloned())
    }

    async fn closeout_delivery_by_id(
        &self,
        delivery_id: i64,
    ) -> Result<Option<CloseoutDeliveryRecord>, DataError> {
        let state = self.state.lock().expect("closeout mock lock");
        Ok(state
            .deliveries
            .iter()
            .find(|item| item.delivery_id == delivery_id)
            .cloned())
    }

    async fn list_closeout_deliveries(
        &self,
        project_id: &str,
        task_id: &str,
        member_filter: Option<&str>,
        after_delivery_id: i64,
        limit: i64,
    ) -> Result<CloseoutDeliveryPage, DataError> {
        let state = self.state.lock().expect("closeout mock lock");
        let after = after_delivery_id.max(0);
        let page_size = limit.clamp(1, MAX_LIST_LIMIT) as usize;
        let mut deliveries: Vec<_> = state
            .deliveries
            .iter()
            .filter(|item| {
                item.project_id == project_id
                    && item.task_id == task_id
                    && item.delivery_id > after
                    && member_filter.is_none_or(|member| item.member_id == member)
            })
            .cloned()
            .collect();
        deliveries.sort_by_key(|item| item.delivery_id);
        let has_more = deliveries.len() > page_size;
        if has_more {
            deliveries.truncate(page_size);
        }
        let next_after_delivery_id = if has_more {
            deliveries.last().map(|item| item.delivery_id)
        } else {
            None
        };
        Ok(CloseoutDeliveryPage {
            deliveries,
            has_more,
            next_after_delivery_id,
        })
    }

    async fn list_active_closeout_deliveries(
        &self,
        project_id: &str,
        task_id: &str,
        target_version: u64,
        direction_sha: &str,
        input_fingerprint: &str,
    ) -> Result<Vec<CloseoutDeliveryRecord>, DataError> {
        let _ = check_i64(target_version, "target_version")?;
        let state = self.state.lock().expect("closeout mock lock");
        let mut rows: Vec<_> = state
            .deliveries
            .iter()
            .filter(|item| {
                item.project_id == project_id
                    && item.task_id == task_id
                    && item.target_version == target_version
                    && item.direction_sha256 == direction_sha
                    && item.input_fingerprint == input_fingerprint
                    && DELIVERY_BLOCKING_STATUSES.contains(&item.status.as_str())
            })
            .cloned()
            .collect();
        rows.sort_by_key(|item| item.delivery_id);
        Ok(rows)
    }

    async fn transition_closeout_delivery(
        &self,
        delivery_id: i64,
        expected_epoch: u64,
        expected_review_version: Option<u64>,
        expected_status: Option<&str>,
        allowed_from: &[&str],
        new_status: &str,
        event: &CloseoutDeliveryEventRecord,
    ) -> Result<Option<(CloseoutDeliveryRecord, Vec<CloseoutDeliveryEventRecord>)>, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let Some(index) = state
            .deliveries
            .iter()
            .position(|item| item.delivery_id == delivery_id)
        else {
            return Ok(None);
        };
        let current = state.deliveries[index].clone();
        if current.epoch != expected_epoch {
            return Err(DataError::Conflict(
                "stale delivery epoch: the reviewer observed an old generation".into(),
            ));
        }
        if let Some(expected_rv) = expected_review_version {
            if current.review_version != expected_rv {
                return Err(DataError::Conflict(format!(
                    "stale review_version: expected {expected_rv}, current is {}",
                    current.review_version
                )));
            }
        }
        if let Some(expected_st) = expected_status {
            if current.status != expected_st {
                return Err(DataError::Conflict(format!(
                    "stale delivery status: expected {expected_st}, current is {}",
                    current.status
                )));
            }
        }
        if !allowed_from.contains(&current.status.as_str()) {
            return Err(DataError::Conflict(format!(
                "delivery status {} does not allow this decision",
                current.status
            )));
        }
        let mut updated = current;
        updated.status = new_status.to_string();
        updated.review_version = updated.review_version.saturating_add(1);
        updated.updated_at = event.created_at;
        state.deliveries[index] = updated.clone();
        state.next_event_id += 1;
        let event_id = state.next_event_id;
        state.events.push(CloseoutDeliveryEventRecord {
            event_id,
            delivery_id,
            ..event.clone()
        });
        let is_terminal = matches!(new_status, "accepted" | "retracted");
        for assignment in &mut state.assignments {
            if assignment.delivery_id == delivery_id && assignment.status == "assigned" {
                if is_terminal {
                    assignment.status = if event.action != "retracted"
                        && assignment.reviewer_member == event.actor_member
                    {
                        "completed".to_string()
                    } else {
                        "released".to_string()
                    };
                    assignment.updated_at = event.created_at;
                } else if event.action != "retracted"
                    && assignment.reviewer_member == event.actor_member
                {
                    assignment.status = "completed".to_string();
                    assignment.updated_at = event.created_at;
                }
            }
        }
        let mut events: Vec<_> = state
            .events
            .iter()
            .filter(|ev| ev.delivery_id == delivery_id)
            .cloned()
            .collect();
        events.sort_by_key(|ev| ev.event_id);
        Ok(Some((updated, events)))
    }

    async fn list_closeout_delivery_events(
        &self,
        delivery_id: i64,
    ) -> Result<Vec<CloseoutDeliveryEventRecord>, DataError> {
        let mut rows: Vec<_> = self
            .state
            .lock()
            .expect("closeout mock lock")
            .events
            .iter()
            .filter(|event| event.delivery_id == delivery_id)
            .cloned()
            .collect();
        rows.sort_by_key(|ev| ev.event_id);
        Ok(rows)
    }
}

#[async_trait]
impl ResearchCloseoutExtendedRepository for MockResearchCloseoutRepo {
    async fn assign_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        assigned_by: &str,
        now: f64,
    ) -> Result<(ReviewAssignmentRecord, bool), DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        if !state
            .deliveries
            .iter()
            .any(|d| d.delivery_id == delivery_id)
        {
            return Err(DataError::NotFound("delivery not found".into()));
        }
        if let Some(existing) = state.assignments.iter().find(|a| {
            a.delivery_id == delivery_id
                && a.reviewer_member == reviewer_member
                && a.status == "assigned"
        }) {
            return Ok((existing.clone(), false));
        }
        state.next_assignment_id += 1;
        let rec = ReviewAssignmentRecord {
            assignment_id: state.next_assignment_id,
            delivery_id,
            reviewer_member: reviewer_member.to_string(),
            assigned_by: assigned_by.to_string(),
            status: "assigned".to_string(),
            created_at: now,
            updated_at: now,
        };
        state.assignments.push(rec.clone());
        Ok((rec, true))
    }

    async fn release_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        now: f64,
    ) -> Result<bool, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        if let Some(a) = state.assignments.iter_mut().find(|a| {
            a.delivery_id == delivery_id
                && a.reviewer_member == reviewer_member
                && a.status == "assigned"
        }) {
            a.status = "released".to_string();
            a.updated_at = now;
            return Ok(true);
        }
        Ok(false)
    }

    async fn complete_reviewer_assignment(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        now: f64,
    ) -> Result<bool, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        if let Some(a) = state.assignments.iter_mut().find(|a| {
            a.delivery_id == delivery_id
                && a.reviewer_member == reviewer_member
                && a.status == "assigned"
        }) {
            a.status = "completed".to_string();
            a.updated_at = now;
            return Ok(true);
        }
        Ok(false)
    }

    async fn is_assigned_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
    ) -> Result<bool, DataError> {
        let state = self.state.lock().expect("closeout mock lock");
        Ok(state.assignments.iter().any(|a| {
            a.delivery_id == delivery_id
                && a.reviewer_member == reviewer_member
                && a.status == "assigned"
        }))
    }

    async fn list_review_queue(
        &self,
        reviewer_member: &str,
        limit: i64,
    ) -> Result<Vec<ReviewQueueEntry>, DataError> {
        let page = limit.clamp(1, MAX_LIST_LIMIT) as usize;
        let state = self.state.lock().expect("closeout mock lock");
        let mut out: Vec<_> = state
            .assignments
            .iter()
            .filter(|a| a.reviewer_member == reviewer_member && a.status == "assigned")
            .filter_map(|a| {
                let d = state.deliveries.iter().find(|d| {
                    d.delivery_id == a.delivery_id
                        && !matches!(d.status.as_str(), "accepted" | "retracted")
                })?;
                Some(ReviewQueueEntry {
                    assignment: a.clone(),
                    delivery: d.clone(),
                })
            })
            .collect();
        out.sort_by_key(|e| e.assignment.delivery_id);
        out.truncate(page);
        Ok(out)
    }

    async fn issue_contribution_receipt(
        &self,
        record: &ContributionReceiptRecord,
    ) -> Result<(ContributionReceiptRecord, bool), DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        if let Some(existing) = state
            .receipts
            .iter()
            .find(|r| r.idempotency_key == record.idempotency_key)
        {
            if existing.project_id != record.project_id
                || existing.task_id != record.task_id
                || existing.delivery_id != record.delivery_id
                || existing.member_id != record.member_id
                || existing.kind != record.kind
                || existing.units != record.units
                || existing.reversal_of != record.reversal_of
            {
                return Err(DataError::Conflict(
                    "idempotency_key already used for a different contribution receipt".into(),
                ));
            }
            return Ok((existing.clone(), false));
        }
        if let Some(did) = record.delivery_id {
            if !state.deliveries.iter().any(|d| d.delivery_id == did) {
                return Err(DataError::NotFound("referenced delivery not found".into()));
            }
        }
        state.receipts.push(record.clone());
        Ok((record.clone(), true))
    }

    async fn reverse_contribution_receipt(
        &self,
        original_receipt_id: &str,
        reversal_receipt_id: &str,
        idempotency_key: &str,
        note: &str,
        issued_by: &str,
        now: f64,
    ) -> Result<(ContributionReceiptRecord, bool), DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        if let Some(existing) = state
            .receipts
            .iter()
            .find(|r| r.idempotency_key == idempotency_key)
        {
            if existing.kind != "reversal"
                || existing.reversal_of.as_deref() != Some(original_receipt_id)
            {
                return Err(DataError::Conflict(
                    "idempotency_key already used for a different receipt".into(),
                ));
            }
            return Ok((existing.clone(), false));
        }
        let orig = state
            .receipts
            .iter()
            .find(|r| r.receipt_id == original_receipt_id)
            .cloned()
            .ok_or_else(|| DataError::NotFound("contribution receipt not found".into()))?;
        if orig.kind == "reversal" {
            return Err(DataError::Conflict(
                "cannot reverse a reversal receipt".into(),
            ));
        }
        if state
            .receipts
            .iter()
            .any(|r| r.reversal_of.as_deref() == Some(original_receipt_id))
        {
            return Err(DataError::Conflict(
                "contribution receipt already reversed".into(),
            ));
        }
        let rev = ContributionReceiptRecord {
            receipt_id: reversal_receipt_id.to_string(),
            project_id: orig.project_id,
            task_id: orig.task_id,
            delivery_id: orig.delivery_id,
            member_id: orig.member_id,
            kind: "reversal".to_string(),
            units: -orig.units,
            note: note.to_string(),
            reversal_of: Some(original_receipt_id.to_string()),
            idempotency_key: idempotency_key.to_string(),
            issued_by: issued_by.to_string(),
            created_at: now,
        };
        state.receipts.push(rev.clone());
        Ok((rev, true))
    }

    async fn list_contribution_receipts(
        &self,
        project_id: &str,
        task_id: &str,
        member_filter: Option<&str>,
        after_receipt_id: Option<&str>,
        limit: i64,
    ) -> Result<ContributionReceiptPage, DataError> {
        let page = limit.clamp(1, MAX_LIST_LIMIT) as usize;
        let state = self.state.lock().expect("closeout mock lock");
        let mut receipts: Vec<_> = state
            .receipts
            .iter()
            .filter(|r| {
                r.project_id == project_id
                    && r.task_id == task_id
                    && member_filter.is_none_or(|m| r.member_id == m)
                    && after_receipt_id.is_none_or(|a| r.receipt_id.as_str() > a)
            })
            .cloned()
            .collect();
        receipts.sort_by(|a, b| a.receipt_id.cmp(&b.receipt_id));
        let has_more = receipts.len() > page;
        if has_more {
            receipts.truncate(page);
        }
        let next_after_receipt_id = if has_more {
            receipts.last().map(|r| r.receipt_id.clone())
        } else {
            None
        };
        Ok(ContributionReceiptPage {
            receipts,
            has_more,
            next_after_receipt_id,
        })
    }

    async fn create_aux_task(&self, record: &AuxTaskRecord) -> Result<AuxTaskRecord, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        if state.aux_tasks.contains_key(&record.aux_id) {
            return Err(DataError::Conflict(format!(
                "aux task {} already exists",
                record.aux_id
            )));
        }
        state
            .aux_tasks
            .insert(record.aux_id.clone(), record.clone());
        Ok(record.clone())
    }

    async fn get_aux_task(&self, aux_id: &str) -> Result<Option<AuxTaskRecord>, DataError> {
        Ok(self
            .state
            .lock()
            .expect("closeout mock lock")
            .aux_tasks
            .get(aux_id)
            .cloned())
    }

    async fn list_aux_tasks(
        &self,
        project_id: &str,
        task_id: &str,
        state_filter: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AuxTaskRecord>, DataError> {
        let page = limit.clamp(1, MAX_LIST_LIMIT) as usize;
        let state = self.state.lock().expect("closeout mock lock");
        Ok(state
            .aux_tasks
            .values()
            .filter(|a| {
                a.project_id == project_id
                    && a.task_id == task_id
                    && state_filter.is_none_or(|s| a.state == s)
            })
            .take(page)
            .cloned()
            .collect())
    }

    async fn claim_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        ttl_seconds: u64,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let task = state
            .aux_tasks
            .get_mut(aux_id)
            .ok_or_else(|| DataError::NotFound("aux task not found".into()))?;
        let claimable = matches!(task.state.as_str(), "open" | "handed_off" | "expired")
            || (task.state == "claimed" && task.lease_expires_at.is_some_and(|e| e <= now));
        if !claimable {
            return Err(DataError::Conflict(
                "aux task is already claimed or not claimable".into(),
            ));
        }
        task.state = "claimed".to_string();
        task.lease_member = Some(member.to_string());
        task.lease_instance = Some(instance_id.to_string());
        task.lease_epoch = task.lease_epoch.saturating_add(1);
        task.lease_expires_at = Some(now + ttl_seconds as f64);
        task.updated_at = now;
        Ok(task.clone())
    }

    async fn renew_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        ttl_seconds: u64,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let task = state
            .aux_tasks
            .get_mut(aux_id)
            .filter(|t| {
                t.state == "claimed"
                    && t.lease_member.as_deref() == Some(member)
                    && t.lease_instance.as_deref() == Some(instance_id)
                    && t.lease_epoch == lease_epoch
                    && t.lease_expires_at.is_some_and(|e| e > now)
            })
            .ok_or_else(|| {
                DataError::Conflict("aux lease is missing, expired, or stale epoch".into())
            })?;
        task.lease_expires_at = Some(now + ttl_seconds as f64);
        task.updated_at = now;
        Ok(task.clone())
    }

    async fn handoff_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        note: &str,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let task = state
            .aux_tasks
            .get_mut(aux_id)
            .filter(|t| {
                t.state == "claimed"
                    && t.lease_member.as_deref() == Some(member)
                    && t.lease_instance.as_deref() == Some(instance_id)
                    && t.lease_epoch == lease_epoch
                    && t.lease_expires_at.is_some_and(|e| e > now)
            })
            .ok_or_else(|| {
                DataError::Conflict("aux lease is missing, expired, or stale epoch".into())
            })?;
        task.state = "handed_off".to_string();
        task.lease_member = None;
        task.lease_instance = None;
        task.lease_expires_at = None;
        task.handoff_note = Some(note.to_string());
        task.updated_at = now;
        Ok(task.clone())
    }

    async fn submit_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        result: &Value,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let task = state
            .aux_tasks
            .get_mut(aux_id)
            .filter(|t| {
                t.state == "claimed"
                    && t.lease_member.as_deref() == Some(member)
                    && t.lease_instance.as_deref() == Some(instance_id)
                    && t.lease_epoch == lease_epoch
                    && t.lease_expires_at.is_some_and(|e| e > now)
            })
            .ok_or_else(|| {
                DataError::Conflict("aux lease is missing, expired, or stale epoch".into())
            })?;
        task.state = "submitted".to_string();
        task.result = Some(result.clone());
        task.updated_at = now;
        Ok(task.clone())
    }

    async fn cancel_aux_task(
        &self,
        aux_id: &str,
        actor_member: &str,
        privileged: bool,
        _note: &str,
        now: f64,
    ) -> Result<CancelAuxTaskOutcome, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let Some(task) = state.aux_tasks.get_mut(aux_id) else {
            return Ok(CancelAuxTaskOutcome::NotFound);
        };
        let is_creator = task.created_by == actor_member;
        let is_active_lease_holder = task.state == "claimed"
            && task.lease_member.as_deref() == Some(actor_member)
            && task.lease_expires_at.is_some_and(|exp| exp > now);
        if !privileged && !is_creator && !is_active_lease_holder {
            return Ok(CancelAuxTaskOutcome::Forbidden);
        }
        if matches!(task.state.as_str(), "accepted" | "cancelled") {
            return Ok(CancelAuxTaskOutcome::InvalidState);
        }
        task.state = "cancelled".to_string();
        task.lease_member = None;
        task.lease_instance = None;
        task.lease_expires_at = None;
        task.updated_at = now;
        Ok(CancelAuxTaskOutcome::Cancelled(task.clone()))
    }

    async fn accept_aux_task(
        &self,
        aux_id: &str,
        reviewer_member: &str,
        _note: &str,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let task = state
            .aux_tasks
            .get_mut(aux_id)
            .filter(|t| {
                t.state == "submitted"
                    && t.lease_member
                        .as_deref()
                        .is_some_and(|m| m != reviewer_member)
            })
            .ok_or_else(|| {
                DataError::Conflict(
                    "aux task must be submitted by another member before acceptance".into(),
                )
            })?;
        task.state = "accepted".to_string();
        task.reviewer_member = Some(reviewer_member.to_string());
        task.updated_at = now;
        Ok(task.clone())
    }

    async fn subscribe_project(
        &self,
        project_id: &str,
        member_id: &str,
        now: f64,
    ) -> Result<(ProjectSubscriptionRecord, bool), DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let key = (project_id.to_string(), member_id.to_string());
        if let Some(existing) = state.subscriptions.get(&key) {
            return Ok((existing.clone(), false));
        }
        let rec = ProjectSubscriptionRecord {
            project_id: project_id.to_string(),
            member_id: member_id.to_string(),
            created_at: now,
        };
        state.subscriptions.insert(key, rec.clone());
        Ok((rec, true))
    }

    async fn unsubscribe_project(
        &self,
        project_id: &str,
        member_id: &str,
    ) -> Result<bool, DataError> {
        Ok(self
            .state
            .lock()
            .expect("closeout mock lock")
            .subscriptions
            .remove(&(project_id.to_string(), member_id.to_string()))
            .is_some())
    }

    async fn list_subscriptions(
        &self,
        member_id: &str,
    ) -> Result<Vec<ProjectSubscriptionRecord>, DataError> {
        let state = self.state.lock().expect("closeout mock lock");
        Ok(state
            .subscriptions
            .values()
            .filter(|s| s.member_id == member_id)
            .cloned()
            .collect())
    }

    async fn ingest_inbox_items(
        &self,
        project_id: &str,
        task_id: &str,
        recipient_member: &str,
        recipient_instance: &str,
        events: &[InboxEventInput],
        now: f64,
    ) -> Result<usize, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let mut added = 0usize;
        for ev in events {
            let dup = state.inbox.iter().any(|i| {
                i.recipient_member == recipient_member
                    && i.recipient_instance == recipient_instance
                    && i.event_id == ev.event_id
            });
            if dup {
                continue;
            }
            state.next_inbox_id += 1;
            let id = state.next_inbox_id;
            state.inbox.push(InboxItemRecord {
                inbox_id: id,
                project_id: project_id.to_string(),
                task_id: task_id.to_string(),
                recipient_member: recipient_member.to_string(),
                recipient_instance: recipient_instance.to_string(),
                event_id: ev.event_id,
                work_id: ev.work_id,
                kind: ev.kind.clone(),
                payload: ev.payload.clone(),
                status: "pending".to_string(),
                due_at: ev.due_at,
                created_at: now,
                updated_at: now,
            });
            added += 1;
        }
        Ok(added)
    }

    async fn list_inbox_items(
        &self,
        recipient_member: &str,
        recipient_instance: &str,
        after_inbox_id: i64,
        limit: i64,
    ) -> Result<InboxPage, DataError> {
        let page = limit.clamp(1, MAX_LIST_LIMIT) as usize;
        let state = self.state.lock().expect("closeout mock lock");
        let mut items: Vec<_> = state
            .inbox
            .iter()
            .filter(|i| {
                i.recipient_member == recipient_member
                    && i.recipient_instance == recipient_instance
                    && i.inbox_id > after_inbox_id.max(0)
            })
            .cloned()
            .collect();
        items.sort_by_key(|i| i.inbox_id);
        let has_more = items.len() > page;
        if has_more {
            items.truncate(page);
        }
        let next_after_inbox_id = if has_more {
            items.last().map(|i| i.inbox_id)
        } else {
            None
        };
        Ok(InboxPage {
            items,
            has_more,
            next_after_inbox_id,
        })
    }

    async fn ack_inbox_item(
        &self,
        inbox_id: i64,
        recipient_member: &str,
        recipient_instance: &str,
        action: &str,
        now: f64,
    ) -> Result<bool, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        if let Some(item) = state.inbox.iter_mut().find(|i| {
            i.inbox_id == inbox_id
                && i.recipient_member == recipient_member
                && i.recipient_instance == recipient_instance
                && matches!(i.status.as_str(), "pending" | "fetched")
        }) {
            item.status = action.to_string();
            item.updated_at = now;
            return Ok(true);
        }
        Ok(false)
    }

    async fn escalate_inbox_items(
        &self,
        member_filter: Option<&str>,
        project_filter: Option<&str>,
        now: f64,
    ) -> Result<u64, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let mut count = 0u64;
        for item in &mut state.inbox {
            if matches!(item.status.as_str(), "pending" | "fetched")
                && item.due_at.is_some_and(|d| d <= now)
                && member_filter.is_none_or(|m| item.recipient_member == m)
                && project_filter.is_none_or(|p| item.project_id == p)
            {
                item.status = "escalated".to_string();
                item.updated_at = now;
                count += 1;
            }
        }
        Ok(count)
    }

    async fn upsert_reactivation_suggestion(
        &self,
        suggestion: &ReactivationSuggestion,
        _now: f64,
    ) -> Result<UpsertReactivationOutcome, DataError> {
        let mut state = self.state.lock().expect("closeout mock lock");
        let Some(existing) = state.reactivations.get_mut(&suggestion.suggestion_id) else {
            state
                .reactivations
                .insert(suggestion.suggestion_id.clone(), suggestion.clone());
            return Ok(UpsertReactivationOutcome::Created);
        };
        if existing.event_id != suggestion.event_id
            || existing.entry_id != suggestion.entry_id
            || existing.module != suggestion.module
            || existing.change != suggestion.change
            || existing.from_revision != suggestion.from_revision
            || existing.to_revision != suggestion.to_revision
        {
            return Ok(UpsertReactivationOutcome::MetadataConflict);
        }
        let mut by_key: BTreeMap<(String, String, i64, String, String), AffectedResearchRoute> =
            existing
                .affected_routes
                .iter()
                .cloned()
                .map(|r| {
                    (
                        (
                            r.project_id.clone(),
                            r.task_id.clone(),
                            r.target_version,
                            r.route_id.clone(),
                            r.pinned_revision.clone(),
                        ),
                        r,
                    )
                })
                .collect();
        let before = by_key.len();
        for r in &suggestion.affected_routes {
            by_key
                .entry((
                    r.project_id.clone(),
                    r.task_id.clone(),
                    r.target_version,
                    r.route_id.clone(),
                    r.pinned_revision.clone(),
                ))
                .or_insert_with(|| r.clone());
        }
        let added = by_key.len() - before;
        existing.affected_routes = by_key.into_values().collect();
        Ok(if added > 0 {
            UpsertReactivationOutcome::Merged {
                added_routes: added,
            }
        } else {
            UpsertReactivationOutcome::Unchanged
        })
    }

    async fn list_reactivation_suggestions(
        &self,
        project_id: &str,
        task_id: &str,
        target_version: Option<i64>,
        limit: i64,
    ) -> Result<Vec<ReactivationSuggestion>, DataError> {
        let page = limit.clamp(1, MAX_LIST_LIMIT) as usize;
        let state = self.state.lock().expect("closeout mock lock");
        Ok(state
            .reactivations
            .values()
            .filter(|s| {
                s.affected_routes.iter().any(|r| {
                    r.project_id == project_id
                        && r.task_id == task_id
                        && target_version.is_none_or(|tv| r.target_version == tv)
                })
            })
            .take(page)
            .cloned()
            .collect())
    }

    async fn summarize_closeout_tasks(
        &self,
        scopes: &[(String, String)],
        member_filter: Option<&str>,
        reviewer_filter: Option<&str>,
    ) -> Result<Vec<CloseoutTaskSummary>, DataError> {
        let state = self.state.lock().expect("closeout mock lock");
        let mut out = Vec::with_capacity(scopes.len());
        for (project_id, task_id) in scopes {
            let mut item = CloseoutTaskSummary {
                project_id: project_id.clone(),
                task_id: task_id.clone(),
                ..Default::default()
            };
            for d in &state.deliveries {
                if &d.project_id == project_id
                    && &d.task_id == task_id
                    && member_filter.is_none_or(|m| d.member_id == m)
                {
                    match d.status.as_str() {
                        "delivered_pending_review" => item.deliveries_pending += 1,
                        "accepted" => item.deliveries_accepted += 1,
                        "repair" => item.deliveries_repair += 1,
                        "disputed" => item.deliveries_disputed += 1,
                        "retracted" => item.deliveries_retracted += 1,
                        _ => {}
                    }
                }
            }
            for a in state.aux_tasks.values() {
                if &a.project_id == project_id && &a.task_id == task_id {
                    match a.state.as_str() {
                        "open" | "handed_off" | "expired" => item.aux_open += 1,
                        "claimed" => item.aux_claimed += 1,
                        "submitted" => item.aux_submitted += 1,
                        _ => {}
                    }
                }
            }
            for a in &state.assignments {
                if a.status == "assigned"
                    && reviewer_filter.is_none_or(|m| a.reviewer_member == m)
                    && state.deliveries.iter().any(|d| {
                        d.delivery_id == a.delivery_id
                            && &d.project_id == project_id
                            && &d.task_id == task_id
                            && !matches!(d.status.as_str(), "accepted" | "retracted")
                    })
                {
                    item.pending_reviews += 1;
                }
            }
            for s in state.reactivations.values() {
                if s.affected_routes
                    .iter()
                    .any(|r| &r.project_id == project_id && &r.task_id == task_id)
                {
                    item.reactivation_suggestions += 1;
                }
            }
            out.push(item);
        }
        Ok(out)
    }
}
