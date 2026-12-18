//! #725 B-batch E1 (#826, #833): in-memory closeout delivery ledger for zero-DB
//! tests. Mirrors the PostgreSQL repository semantics under a single mutex:
//! atomic authority & backfill verification, `event_ids` attribution/kind check,
//! fingerprint deduplication, keyset pagination, conditional transitions with
//! `review_version` increments, and same-snapshot event readback.

use crate::{DataError, ResearchCloseoutRepository};
use async_trait::async_trait;
use pm_domain::research_closeout::{
    delivery_blocker_reason, direction_sha256, normalize_direction, normalize_event_ids,
    same_receipt_content, CloseoutDeliveryAuthorityCheck, CloseoutDeliveryBlockerQuery,
    CloseoutDeliveryEventRecord, CloseoutDeliveryPage, CloseoutDeliveryRecord, CloseoutWorkEvent,
    CloseoutWorkOrder, RecordCloseoutDeliveryOutcome, ALLOWED_PRODUCER_EVENT_KINDS,
    DELIVERY_BLOCKING_STATUSES, HANDOFF_BACKFILL_EVENT_KINDS,
};
use std::collections::{BTreeSet, HashMap, HashSet};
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
            let has_backfill = state.work_events.iter().any(|ev| {
                ev.work_id == canonical.work_id
                    && ev.epoch == canonical.epoch
                    && ev.operator == canonical.member_id
                    && ev.agent == canonical.instance_id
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
