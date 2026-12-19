//! Closeout A durable shared ledger for cross-member delivery dedup, inbox
//! acknowledgements and auxiliary research work. It is a local/isolated
//! service-layer prototype: a production deployment can map the same records
//! to PostgreSQL and the original Host auth/lease checks.

use pm_service::research_loop::{atomic_write_bytes, StateLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

pub const LEDGER_SCHEMA_VERSION: u32 = 1;
pub const DELIVERED_PENDING_REVIEW: &str = "delivered_pending_review";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SharedLedger {
    pub schema_version: u32,
    #[serde(default)]
    pub deliveries: Vec<Delivery>,
    #[serde(default)]
    pub inbox: Vec<InboxEntry>,
    #[serde(default)]
    pub aux: Vec<AuxWork>,
}

impl Default for SharedLedger {
    fn default() -> Self {
        Self {
            schema_version: LEDGER_SCHEMA_VERSION,
            deliveries: Vec::new(),
            inbox: Vec::new(),
            aux: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub project_id: String,
    pub task_id: String,
    pub target_version: u64,
    pub direction: String,
    pub input_fingerprint: String,
    pub attempt_purpose: String,
    pub work_id: u64,
    pub member_id: String,
    pub instance_id: String,
    pub epoch: u64,
    pub event_ids: Vec<u64>,
    /// `delivered_pending_review`, `accepted`, `retracted`, `repair`, ...
    pub status: String,
    pub created_at: u64,
}

impl Delivery {
    pub fn fingerprint(&self) -> String {
        fingerprint(
            &self.project_id,
            &self.task_id,
            self.target_version,
            &self.direction,
            &self.input_fingerprint,
        )
    }
}

pub fn fingerprint(
    project_id: &str,
    task_id: &str,
    target_version: u64,
    direction: &str,
    input_fingerprint: &str,
) -> String {
    json!([
        project_id,
        task_id,
        target_version,
        direction,
        input_fingerprint,
    ])
    .to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InboxEntry {
    pub recipient_member: String,
    pub recipient_instance: String,
    pub event_id: u64,
    pub work_id: u64,
    pub kind: String,
    pub source_event: Option<u64>,
    pub target_work: Option<u64>,
    pub decision_id: Option<u64>,
    /// `pending`, `acked`, `escalated`
    pub status: String,
    pub first_seen_at: u64,
    pub deadline: Option<u64>,
    pub content_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuxLease {
    pub member_id: String,
    pub instance_id: String,
    pub epoch: u64,
    pub expires_at: u64,
    pub renewed_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuxWork {
    pub aux_id: String,
    pub project_id: String,
    pub task_id: String,
    /// `source_extract`, `counterexample_reproduce`, `reproduce`
    pub kind: String,
    pub input_snapshot: String,
    /// `open`, `leased`, `submitted`, `accepted`, `cancelled`, `expired`, `handed_off`
    pub state: String,
    pub lease: Option<AuxLease>,
    pub result: Option<Value>,
    pub handoff_note: Option<String>,
    pub history: Vec<Value>,
}

impl SharedLedger {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != LEDGER_SCHEMA_VERSION {
            return Err(format!(
                "unsupported shared ledger schema_version {}",
                self.schema_version
            ));
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("read shared ledger failed: {e}")),
        };
        let ledger: Self = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("invalid shared ledger JSON: {e}"))?;
        ledger.validate()?;
        Ok(ledger)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("serialize shared ledger failed: {e}"))?;
        bytes.push(b'\n');
        atomic_write_bytes(path, &bytes)
    }

    pub fn record_delivery(&mut self, delivery: Delivery) -> Result<(), String> {
        self.validate()?;
        if let Some(existing) = self.deliveries.iter().find(|item| {
            item.work_id == delivery.work_id
                && item.epoch == delivery.epoch
                && item.member_id == delivery.member_id
        }) {
            if existing.project_id != delivery.project_id || existing.task_id != delivery.task_id {
                return Err(
                    "delivery receipt conflict: existing record belongs to a different project/task"
                        .into(),
                );
            }
            return Ok(());
        }
        self.deliveries.push(delivery);
        Ok(())
    }

    /// A plain "new" attempt is blocked by an unretracted delivered result
    /// for the same project/task/version/direction/input fingerprint.
    /// Handoff recovery may reclaim the *same* work_id; D cannot claim a new
    /// work with the same fingerprint. Explicit repair/new-evidence/new-version
    /// attempts are separate auditable purposes, not silent bypasses.
    #[allow(clippy::too_many_arguments)]
    pub fn delivery_blocker(
        &self,
        project_id: &str,
        task_id: &str,
        target_version: u64,
        direction: &str,
        input_fingerprint: &str,
        attempt_purpose: &str,
        work_id: Option<u64>,
    ) -> Option<String> {
        let fp = fingerprint(
            project_id,
            task_id,
            target_version,
            direction,
            input_fingerprint,
        );
        let explicit = matches!(
            attempt_purpose,
            "repair" | "new_evidence" | "new_version" | "independent_reproduce"
        );
        for item in &self.deliveries {
            if item.fingerprint() != fp {
                continue;
            }
            let active = matches!(item.status.as_str(), DELIVERED_PENDING_REVIEW | "accepted");
            if !active {
                continue;
            }
            if matches!(attempt_purpose, "handover_recovery" | "recovered_handoff")
                && work_id == Some(item.work_id)
            {
                continue;
            }
            if explicit {
                continue;
            }
            return Some(format!(
                "duplicate_delivery_pending_review: work_id={} epoch={} member={} status={} purpose={}",
                item.work_id, item.epoch, item.member_id, item.status, attempt_purpose
            ));
        }
        None
    }

    pub fn mark_delivery(&mut self, work_id: u64, epoch: u64, status: &str) -> bool {
        let Some(item) = self
            .deliveries
            .iter_mut()
            .find(|d| d.work_id == work_id && d.epoch == epoch)
        else {
            return false;
        };
        item.status = status.to_string();
        true
    }

    pub fn mark_delivery_scoped(
        &mut self,
        project_id: &str,
        task_id: &str,
        work_id: u64,
        epoch: u64,
        status: &str,
    ) -> bool {
        let Some(item) = self.deliveries.iter_mut().find(|d| {
            d.project_id == project_id
                && d.task_id == task_id
                && d.work_id == work_id
                && d.epoch == epoch
        }) else {
            return false;
        };
        item.status = status.to_string();
        true
    }

    /// Persist pending inbox entries, deduplicating by (recipient, event_id).
    pub fn ingest_events(
        &mut self,
        recipient_member: &str,
        recipient_instance: &str,
        work_id: u64,
        events: &[Value],
        now: u64,
        deadline: Option<u64>,
    ) -> usize {
        let mut added = 0;
        for event in events {
            let Some(event_id) = event.get("event_id").and_then(Value::as_u64) else {
                continue;
            };
            if self.inbox.iter().any(|item| {
                item.recipient_member == recipient_member
                    && item.recipient_instance == recipient_instance
                    && item.event_id == event_id
            }) {
                continue;
            }
            let content = event
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .as_bytes();
            let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(content));
            self.inbox.push(InboxEntry {
                recipient_member: recipient_member.into(),
                recipient_instance: recipient_instance.into(),
                event_id,
                work_id: event
                    .get("work_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(work_id),
                kind: event
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("event")
                    .into(),
                source_event: event.get("source_event").and_then(Value::as_u64),
                target_work: event.get("target_work").and_then(Value::as_u64),
                decision_id: event.get("decision_id").and_then(Value::as_u64),
                status: "pending".into(),
                first_seen_at: now,
                deadline,
                content_sha256: digest,
            });
            added += 1;
        }
        added
    }

    pub fn ack_inbox(
        &mut self,
        recipient_member: &str,
        recipient_instance: &str,
        event_id: u64,
    ) -> bool {
        let Some(item) = self.inbox.iter_mut().find(|item| {
            item.recipient_member == recipient_member
                && item.recipient_instance == recipient_instance
                && item.event_id == event_id
        }) else {
            return false;
        };
        if item.status == "escalated" {
            return false;
        }
        if item.status == "pending" {
            item.status = "acked".into();
        }
        true
    }

    /// Escalate still-pending items whose deadline has passed.
    pub fn escalate_due(&mut self, now: u64) -> usize {
        let mut count = 0;
        for item in &mut self.inbox {
            if item.status == "pending" && item.deadline.is_some_and(|d| d <= now) {
                item.status = "escalated".into();
                count += 1;
            }
        }
        count
    }

    pub fn create_aux(&mut self, mut work: AuxWork) -> Result<(), String> {
        if !matches!(
            work.kind.as_str(),
            "source_extract" | "counterexample_reproduce" | "reproduce"
        ) {
            return Err(
                "aux kind must be source_extract, counterexample_reproduce or reproduce".into(),
            );
        }
        if work.aux_id.trim().is_empty() || self.aux.iter().any(|item| item.aux_id == work.aux_id) {
            return Err("aux_id is empty or duplicate".into());
        }
        work.state = "open".into();
        work.lease = None;
        work.result = None;
        work.handoff_note = None;
        work.history.clear();
        work.history.push(json!({"op":"create","at": now_secs()}));
        self.aux.push(work);
        Ok(())
    }

    fn aux_mut(&mut self, aux_id: &str) -> Result<&mut AuxWork, String> {
        self.aux
            .iter_mut()
            .find(|item| item.aux_id == aux_id)
            .ok_or_else(|| "unknown aux work".to_string())
    }

    pub fn claim_aux(
        &mut self,
        aux_id: &str,
        member_id: &str,
        instance_id: &str,
        now: u64,
        ttl_seconds: u64,
    ) -> Result<AuxLease, String> {
        let item = self.aux_mut(aux_id)?;
        if !matches!(item.state.as_str(), "open" | "handed_off" | "expired") {
            return Err(format!("aux work is not claimable: {}", item.state));
        }
        let epoch = item
            .history
            .iter()
            .filter(|h| h.get("op").and_then(Value::as_str) == Some("claim"))
            .count() as u64
            + 1;
        let lease = AuxLease {
            member_id: member_id.into(),
            instance_id: instance_id.into(),
            epoch,
            expires_at: now.saturating_add(ttl_seconds),
            renewed_count: 0,
        };
        item.lease = Some(lease.clone());
        item.state = "leased".into();
        item.history.push(
            json!({"op":"claim","member":member_id,"instance":instance_id,"epoch":epoch,"at":now}),
        );
        Ok(lease)
    }

    pub fn renew_aux(
        &mut self,
        aux_id: &str,
        member_id: &str,
        instance_id: &str,
        epoch: u64,
        now: u64,
        ttl_seconds: u64,
    ) -> Result<u64, String> {
        let item = self.aux_mut(aux_id)?;
        let lease = item.lease.as_mut().ok_or("aux work has no lease")?;
        if item.state != "leased" || lease.expires_at <= now {
            return Err("aux lease expired or not active".into());
        }
        if lease.member_id != member_id || lease.instance_id != instance_id || lease.epoch != epoch
        {
            return Err("aux lease member/instance/epoch mismatch".into());
        }
        lease.expires_at = now.saturating_add(ttl_seconds);
        lease.renewed_count = lease.renewed_count.saturating_add(1);
        let new_expiry = lease.expires_at;
        item.history
            .push(json!({"op":"renew","epoch":epoch,"at":now,"expires_at":new_expiry}));
        Ok(new_expiry)
    }

    pub fn cancel_aux(&mut self, aux_id: &str, now: u64) -> Result<(), String> {
        let item = self.aux_mut(aux_id)?;
        if matches!(item.state.as_str(), "accepted" | "cancelled") {
            return Err(format!("aux work cannot be cancelled: {}", item.state));
        }
        item.state = "cancelled".into();
        item.lease = None;
        item.history.push(json!({"op":"cancel","at":now}));
        Ok(())
    }

    pub fn expire_aux(&mut self, aux_id: &str, now: u64) -> Result<(), String> {
        let item = self.aux_mut(aux_id)?;
        let expired = item
            .lease
            .as_ref()
            .is_some_and(|lease| lease.expires_at <= now);
        if item.state != "leased" || !expired {
            return Err("aux lease is not expired".into());
        }
        item.state = "expired".into();
        item.lease = None;
        item.history.push(json!({"op":"expire","at":now}));
        Ok(())
    }

    pub fn handoff_aux(
        &mut self,
        aux_id: &str,
        member_id: &str,
        instance_id: &str,
        epoch: u64,
        note: &str,
        now: u64,
    ) -> Result<(), String> {
        let item = self.aux_mut(aux_id)?;
        let lease = item.lease.as_ref().ok_or("aux work has no lease")?;
        if item.state != "leased"
            || lease.expires_at <= now
            || lease.member_id != member_id
            || lease.instance_id != instance_id
            || lease.epoch != epoch
        {
            return Err("aux handoff needs the active lease member/instance/epoch".into());
        }
        item.state = "handed_off".into();
        item.lease = None;
        item.handoff_note = Some(note.into());
        item.history
            .push(json!({"op":"handoff","member":member_id,"epoch":epoch,"at":now}));
        Ok(())
    }

    pub fn submit_aux(
        &mut self,
        aux_id: &str,
        member_id: &str,
        instance_id: &str,
        epoch: u64,
        result: Value,
        now: u64,
    ) -> Result<(), String> {
        let item = self.aux_mut(aux_id)?;
        let lease = item.lease.as_ref().ok_or("aux work has no lease")?;
        if item.state != "leased"
            || lease.expires_at <= now
            || lease.member_id != member_id
            || lease.instance_id != instance_id
            || lease.epoch != epoch
        {
            return Err("aux submit needs the active lease member/instance/epoch".into());
        }
        item.state = "submitted".into();
        item.result = Some(result);
        item.history
            .push(json!({"op":"submit","member":member_id,"epoch":epoch,"at":now}));
        Ok(())
    }

    pub fn accept_aux(&mut self, aux_id: &str, reviewer: &str, now: u64) -> Result<(), String> {
        let reviewer = reviewer.trim();
        if reviewer.is_empty() {
            return Err("reviewer is required".into());
        }
        let item = self.aux_mut(aux_id)?;
        if item.state != "submitted" {
            return Err("only submitted aux work can be accepted".into());
        }
        let author = item
            .lease
            .as_ref()
            .map(|lease| lease.member_id.trim())
            .filter(|member| !member.is_empty())
            .ok_or_else(|| "aux work is missing its submitting author lease".to_string())?;
        if author == reviewer {
            return Err("independent reviewer required; author cannot self-accept".into());
        }
        item.state = "accepted".into();
        item.lease = None;
        item.history
            .push(json!({"op":"accept","reviewer":reviewer,"at":now}));
        Ok(())
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct LedgerGuard {
    _lock: StateLock,
}

impl LedgerGuard {
    pub fn acquire(ledger_path: &Path) -> Result<Self, String> {
        Self::acquire_with_timeout(ledger_path, Duration::from_secs(5))
    }

    pub fn acquire_with_timeout(ledger_path: &Path, timeout: Duration) -> Result<Self, String> {
        Ok(Self {
            _lock: StateLock::acquire_with_timeout(ledger_path, timeout)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_dedup_blocks_d_but_allows_c_handover_and_explicit_purposes() {
        let mut ledger = SharedLedger::default();
        ledger
            .record_delivery(Delivery {
                project_id: "p".into(),
                task_id: "t".into(),
                target_version: 1,
                direction: "A".into(),
                input_fingerprint: "ctx".into(),
                attempt_purpose: "new".into(),
                work_id: 1,
                member_id: "a".into(),
                instance_id: "inst-a".into(),
                epoch: 1,
                event_ids: vec![3, 4],
                status: DELIVERED_PENDING_REVIEW.into(),
                created_at: 1,
            })
            .unwrap();
        assert!(ledger
            .delivery_blocker("p", "t", 1, "A", "ctx", "new", Some(2))
            .is_some());
        assert!(ledger
            .delivery_blocker("p", "t", 1, "A", "ctx", "handover_recovery", Some(1))
            .is_none());
        assert!(ledger
            .delivery_blocker("p", "t", 1, "A", "ctx", "new", Some(1))
            .is_some());
        assert!(ledger
            .delivery_blocker("p", "t", 1, "A", "ctx", "repair", Some(2))
            .is_none());
        assert!(ledger
            .delivery_blocker("p", "t", 1, "A", "ctx", "new_evidence", Some(2))
            .is_none());
        assert!(ledger
            .delivery_blocker("p", "t", 2, "A", "ctx", "new", Some(2))
            .is_none());
        assert!(ledger
            .delivery_blocker("p", "t", 1, "B", "ctx", "new", Some(2))
            .is_none());
        // Retraction clears the duplicate block.
        assert!(ledger.mark_delivery(1, 1, "retracted"));
        assert!(ledger
            .delivery_blocker("p", "t", 1, "A", "ctx", "new", Some(2))
            .is_none());
        // Exact duplicate delivery record is idempotent.
        let ledger_len = ledger.deliveries.len();
        ledger
            .record_delivery(ledger.deliveries[0].clone())
            .unwrap();
        assert_eq!(ledger.deliveries.len(), ledger_len);
    }

    #[test]
    fn inbox_is_persistent_deduped_acked_and_escalated() {
        let mut ledger = SharedLedger::default();
        let events = vec![
            json!({"event_id": 3, "kind": "observation", "source_event": null}),
            json!({"event_id": 4, "kind": "blocked", "decision_id": 1, "content": "x"}),
        ];
        assert_eq!(
            ledger.ingest_events("b", "inst-b", 2, &events, 10, Some(20)),
            2
        );
        assert_eq!(
            ledger.ingest_events("b", "inst-b", 2, &events, 11, Some(20)),
            0
        );
        assert_eq!(ledger.inbox.len(), 2);
        assert!(ledger.ack_inbox("b", "inst-b", 3));
        assert!(ledger.ack_inbox("b", "inst-b", 3));
        assert_eq!(ledger.inbox[0].status, "acked");
        assert_eq!(ledger.inbox[1].status, "pending");
        assert_eq!(ledger.escalate_due(19), 0);
        assert_eq!(ledger.escalate_due(20), 1);
        assert_eq!(ledger.inbox[1].status, "escalated");
    }

    #[test]
    fn aux_claim_renew_expire_handoff_submit_accept_and_self_review_rejected() {
        let mut ledger = SharedLedger::default();
        ledger
            .create_aux(AuxWork {
                aux_id: "aux-1".into(),
                project_id: "p".into(),
                task_id: "t".into(),
                kind: "counterexample_reproduce".into(),
                input_snapshot: "sha256:abc".into(),
                state: "open".into(),
                lease: None,
                result: None,
                handoff_note: None,
                history: vec![],
            })
            .unwrap();
        let lease = ledger.claim_aux("aux-1", "a", "inst-a", 100, 10).unwrap();
        assert!(ledger.claim_aux("aux-1", "b", "inst-b", 100, 10).is_err());
        assert_eq!(
            ledger
                .renew_aux("aux-1", "a", "inst-a", lease.epoch, 105, 10)
                .unwrap(),
            115
        );
        assert!(ledger
            .renew_aux("aux-1", "b", "inst-b", lease.epoch, 106, 10)
            .is_err());
        ledger
            .handoff_aux("aux-1", "a", "inst-a", lease.epoch, "checked", 107)
            .unwrap();
        let lease_b = ledger.claim_aux("aux-1", "b", "inst-b", 108, 10).unwrap();
        assert!(lease_b.epoch > lease.epoch);
        ledger
            .submit_aux(
                "aux-1",
                "b",
                "inst-b",
                lease_b.epoch,
                json!({"reproduced": true}),
                109,
            )
            .unwrap();
        assert!(ledger.accept_aux("aux-1", "b", 110).is_err());
        ledger.accept_aux("aux-1", "reviewer", 110).unwrap();
        assert_eq!(ledger.aux[0].state, "accepted");
        // Expiry and cancel paths.
        ledger
            .create_aux(AuxWork {
                aux_id: "aux-2".into(),
                project_id: "p".into(),
                task_id: "t".into(),
                kind: "source_extract".into(),
                input_snapshot: "sha256:def".into(),
                state: "open".into(),
                lease: None,
                result: None,
                handoff_note: None,
                history: vec![],
            })
            .unwrap();
        let lease2 = ledger.claim_aux("aux-2", "a", "inst-a", 200, 5).unwrap();
        ledger.expire_aux("aux-2", 206).unwrap();
        assert_eq!(ledger.aux[1].state, "expired");
        assert!(ledger
            .submit_aux("aux-2", "a", "inst-a", lease2.epoch, json!({}), 207)
            .is_err());
        let next = ledger.claim_aux("aux-2", "a", "inst-a", 208, 10).unwrap();
        assert!(next.epoch > lease2.epoch);
        assert!(ledger
            .submit_aux("aux-2", "a", "inst-a", lease2.epoch, json!({}), 209)
            .is_err());
        ledger
            .submit_aux("aux-2", "a", "inst-a", next.epoch, json!({"ok":true}), 209)
            .unwrap();
        assert!(ledger.cancel_aux("aux-1", 300).is_err());
        let dir = std::env::temp_dir().join(format!("pm-ledger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ledger.json");
        let _guard = LedgerGuard::acquire(&path).unwrap();
        ledger.save_atomic(&path).unwrap();
        ledger.accept_aux("aux-2", "other", 210).unwrap();
        ledger.save_atomic(&path).unwrap();
        let loaded = SharedLedger::load(&path).unwrap();
        assert_eq!(loaded, ledger);
        assert_eq!(loaded.aux.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ledger_hardening_fingerprint_aux_and_inbox() {
        assert_ne!(
            fingerprint("a|b", "c", 1, "d", "e"),
            fingerprint("a", "b|c", 1, "d", "e")
        );
        let mut ledger = SharedLedger::default();
        assert_eq!(
            ledger.ingest_events(
                "b",
                "inst-b",
                0,
                &[json!({"event_id": 7, "work_id": 42, "kind": "observation", "content": "hi"})],
                10,
                Some(15)
            ),
            1
        );
        assert_eq!(ledger.inbox[0].work_id, 42);
        assert_eq!(ledger.escalate_due(15), 1);
        assert!(!ledger.ack_inbox("b", "inst-b", 7));

        ledger
            .create_aux(AuxWork {
                aux_id: "aux-exp".into(),
                project_id: "p".into(),
                task_id: "t".into(),
                kind: "reproduce".into(),
                input_snapshot: "snap".into(),
                state: "open".into(),
                lease: None,
                result: None,
                handoff_note: None,
                history: vec![json!({"forged": true})],
            })
            .unwrap();
        assert_eq!(ledger.aux[0].history.len(), 1);
        ledger.claim_aux("aux-exp", "a", "a:1", 10, 5).unwrap();
        ledger.expire_aux("aux-exp", 15).unwrap();
        let l2 = ledger.claim_aux("aux-exp", "b", "b:1", 16, 10).unwrap();
        ledger
            .submit_aux("aux-exp", "b", "b:1", l2.epoch, json!({"ok": true}), 17)
            .unwrap();
        assert!(ledger.accept_aux("aux-exp", "   ", 18).is_err());
        ledger.aux[0].lease = None;
        assert!(ledger.accept_aux("aux-exp", "c", 18).is_err());
    }
}
