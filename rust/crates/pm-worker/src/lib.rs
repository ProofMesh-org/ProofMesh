//! Transport-independent Worker registration. The caller owns authentication and I/O.
#[cfg(target_os = "linux")]
mod hardware;
pub mod inventory;
pub mod lease;
#[cfg(target_os = "linux")]
pub mod personal;
pub mod recovery;
use pm_executor::capacity::{MemoryPressure, MemorySample};
pub mod transport;
use pm_domain::{
    InventoryBatch, INVENTORY_FIELDS, MAX_INVENTORY_PARTS, MAX_STAGED_INVENTORY_BYTES,
};
use serde_json::{json, Map, Value};
use thiserror::Error;

const PAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_NAMES: usize = 16384;

#[derive(Debug, Error, PartialEq)]
pub enum Error {
    #[error("invalid Host URL, timeout or credentials")]
    Configuration,
    #[error("Host responded with HTTP {0}")]
    Status(u16),
    #[error("invalid or oversized inventory")]
    InvalidInventory,
    #[error("no random instance ID available")]
    Random,
    #[error("heartbeat failed")]
    Transport,
    #[error("incomplete inventory acknowledgement")]
    MissingAck,
    #[error("invalid heartbeat reply")]
    InvalidReply,
    #[error("retired worker instance")]
    Retired,
    #[error("completion journal unavailable or invalid")]
    Journal,
    #[error("completion delivery is unconfirmed; do not replay")]
    Unconfirmed,
    #[error("a different completion was already reserved for this attempt")]
    CompletionConflict,
    #[error("worker is not ready for claims")]
    NotReady,
}

fn nonce() -> Result<String, Error> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| Error::Random)?;
    Ok(hex::encode(bytes))
}

fn valid_path_segment(id: &str) -> bool {
    !id.is_empty() && !matches!(id, "." | "..") && !id.contains(['/', '\\'])
}

type Object = Map<String, Value>;

/// Partition the six inventory fields together. Reserve the largest possible
/// descriptor so the actual encoded request never crosses the wire limit.
fn split(payload: &mut Value, id: &str, limit: usize) -> Result<Vec<Object>, Error> {
    let caps = payload["capabilities"]
        .as_object_mut()
        .ok_or(Error::InvalidInventory)?;
    let mut inventories = Vec::new();
    let mut empty = Object::new();
    for name in INVENTORY_FIELDS {
        if let Some(field) = caps.remove(name) {
            let Value::Array(items) = field else {
                return Err(Error::InvalidInventory);
            };
            inventories.push((name, items));
            empty.insert(name.into(), json!([]));
        }
    }
    caps.extend(empty.clone());
    caps.insert(
        "inventory_batch".into(),
        json!({"id":id,"index":MAX_INVENTORY_PARTS,"total":MAX_INVENTORY_PARTS}),
    );
    let budget = limit
        .checked_sub(payload.to_string().len())
        .ok_or(Error::InvalidInventory)?;
    let mut page = empty.clone();
    let mut pages = Vec::new();
    let (mut used, mut staged) = (0, 0);
    for (name, items) in inventories {
        for item in items {
            if !item.is_string() {
                return Err(Error::InvalidInventory);
            }
            let size = item.to_string().len();
            if size > budget {
                return Err(Error::InvalidInventory);
            }
            let count = page[name].as_array().unwrap().len();
            if count >= MAX_NAMES || used + size + usize::from(count != 0) > budget {
                staged += Value::Object(page.clone()).to_string().len();
                pages.push(page);
                if pages.len() >= usize::from(MAX_INVENTORY_PARTS)
                    || staged > MAX_STAGED_INVENTORY_BYTES
                {
                    return Err(Error::InvalidInventory);
                }
                page = empty.clone();
                used = 0;
            }
            let entries = page.get_mut(name).unwrap().as_array_mut().unwrap();
            used += size + usize::from(!entries.is_empty());
            entries.push(item);
        }
    }
    if staged + Value::Object(page.clone()).to_string().len() > MAX_STAGED_INVENTORY_BYTES {
        return Err(Error::InvalidInventory);
    }
    pages.push(page);
    Ok(pages)
}

pub struct Registration {
    worker: String,
    instance: String,
    generation: Option<u64>,
    passed_l1: Option<String>,
    shared_drafts: bool,
    ready: bool,
    retired: bool,
    pending_claim_id: Option<String>,
    pressure: MemoryPressure,
    #[cfg(target_os = "linux")]
    hardware: hardware::Cache,
}
impl Registration {
    pub fn new(worker: String) -> Result<Self, Error> {
        Ok(Self {
            worker,
            instance: nonce()?,
            generation: None,
            passed_l1: None,
            shared_drafts: false,
            ready: false,
            retired: false,
            pending_claim_id: None,
            pressure: MemoryPressure::default(),
            #[cfg(target_os = "linux")]
            hardware: hardware::Cache::default(),
        })
    }
    /// Call before polling and before a heartbeat. Recovery never re-enables
    /// claims until the Host has accepted a fresh heartbeat.
    pub fn sample_capacity(
        &mut self,
        now: std::time::Instant,
        read: impl FnOnce() -> MemorySample,
    ) -> Value {
        let sample = self.pressure.update(now, read);
        if self.pressure.paused() {
            self.ready = false;
        }
        json!({"available_bytes":sample.available_bytes,"total_bytes":sample.total_bytes,
            "cgroup_remaining_bytes":sample.cgroup_remaining_bytes,"cgroup_oom_kill":sample.cgroup_oom_kill,
            "paused":self.pressure.paused(),"recovery_samples":self.pressure.recovery_samples()})
    }

    /// Send each page once. Retry a failed upload from page zero with a fresh ID.
    /// The caller supplies capacity, backend and any self-check results.
    pub fn heartbeat(
        &mut self,
        mut payload: Value,
        mut post: impl FnMut(&Value) -> Result<Value, Error>,
    ) -> Result<Value, Error> {
        self.ready = false;
        if self.retired {
            return Err(Error::Retired);
        }
        if payload["backend"] != "lean" || !payload["capabilities"].is_object() {
            return Err(Error::InvalidInventory);
        }
        payload["worker_id"] = json!(self.worker);
        payload["worker_version"] = json!(env!("CARGO_PKG_VERSION"));
        let caps = payload["capabilities"].as_object_mut().unwrap();
        // Only the isolated participant constructor can opt into a different scope.
        caps.insert("only_own".into(), json!(!self.shared_drafts));
        if self.shared_drafts {
            caps.insert("participant_shared_drafts".into(), json!(true));
        } else {
            caps.remove("participant_shared_drafts");
        }
        caps.insert("kinds".into(), json!(["L1"]));
        caps.insert("classes".into(), json!(["SHORT"]));
        caps.insert("protocol_version".into(), json!(1));
        caps.insert(
            "worker_build_version".into(),
            json!(env!("CARGO_PKG_VERSION")),
        );
        caps.insert("selfcheck_instance".into(), json!(self.instance));
        if !caps.get("selfcheck").is_some_and(Value::is_object) {
            return Err(Error::InvalidInventory);
        }
        // The Host can keep an earlier success healthy for a grace period.
        // A new local failure must revoke that evidence even if delivery fails.
        let result = &caps["selfcheck"]["result"];
        if !result.is_null() {
            self.passed_l1 = result["id"]
                .as_str()
                .filter(|id| {
                    !id.is_empty()
                        && result["checks"]["L1"]["ok"] == true
                        && (!self.shared_drafts || result["checks"]["L1_MATHLIB"]["ok"] == true)
                })
                .map(str::to_owned);
        }
        let id = nonce()?;
        let pages = split(&mut payload, &id, PAGE_BYTES)?;
        let total = pages.len() as u16;
        for (index, page) in pages.into_iter().enumerate() {
            let caps = payload["capabilities"].as_object_mut().unwrap();
            caps.extend(page);
            caps.remove("inventory_batch");
            if total > 1 {
                let batch = InventoryBatch {
                    id: id.clone(),
                    index: index as u16,
                    total,
                };
                caps.insert("inventory_batch".into(), json!(batch));
            }
            let reply = post(&payload)?;
            if reply["selfcheck_retired"] == true {
                self.retired = true;
                return Err(Error::Retired);
            }
            if reply["ok"] != true || reply["worker_id"] != self.worker {
                return Err(Error::InvalidReply);
            }
            if index + 1 < usize::from(total) {
                if reply["inventory_batch"] != id {
                    return Err(Error::MissingAck);
                }
                continue;
            }
            let generation = reply["selfcheck_generation"].as_u64().filter(|g| *g > 0);
            if self.generation.is_some() && self.generation != generation {
                return Err(Error::InvalidReply);
            }
            self.generation = generation;
            let confirmed = self.passed_l1.as_deref().is_some_and(|id| {
                if self.shared_drafts {
                    reply["participant_shared_drafts"] == true && reply["selfcheck_confirmed"] == id
                } else {
                    reply["selfcheck_accepted"] == id || reply["selfcheck_confirmed"] == id
                }
            });
            self.ready = confirmed
                && !self.pressure.paused()
                && generation.is_some()
                && reply["protocol_version"] == 1
                && reply["effective_kinds"]
                    .as_array()
                    .is_some_and(|values| values.iter().any(|value| value == "L1"))
                && reply["health_status"] == "HEALTHY"
                && reply["broadcasts"]["schedule"]["mode"] != "pause";
            return Ok(reply);
        }
        Err(Error::InvalidInventory)
    }
    /// The public API only constructs member-scoped claims.
    pub fn personal_claim(&self) -> Result<Value, Error> {
        if self.shared_drafts {
            return Err(Error::NotReady);
        }
        self.draft_claim()
    }
    fn draft_claim(&self) -> Result<Value, Error> {
        self.draft_claim_with_id(&nonce()?)
    }
    pub(crate) fn draft_claim_with_id(&self, claim_id: &str) -> Result<Value, Error> {
        if self.retired {
            return Err(Error::Retired);
        }
        if !self.ready {
            return Err(Error::NotReady);
        }
        Ok(
            json!({"worker_id":self.worker,"instance_id":self.instance,"claim_id":claim_id,"backend":"lean","only_own":!self.shared_drafts,"wait_seconds":0,"kinds":["L1"],"classes":["SHORT"]}),
        )
    }
    pub(crate) fn pending_claim_id(&self) -> Option<&str> {
        self.pending_claim_id.as_deref()
    }
    pub(crate) fn set_pending_claim_id(&mut self, claim_id: Option<String>) {
        self.pending_claim_id = claim_id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CHECK: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    fn input(n: usize) -> Value {
        json!({"backend":"lean","capabilities":{
            "selfcheck":{"interval_seconds":1800,"result":{"id":CHECK,"checks":{"L1":{"ok":true}}}},
            "modules":(0..n).map(|i|format!("Test.M{i}")).collect::<Vec<_>>()
        }})
    }
    fn healthy() -> Value {
        json!({"ok":true,"worker_id":"test","selfcheck_generation":1,"selfcheck_confirmed":CHECK,
            "health_status":"HEALTHY","protocol_version":1,"effective_kinds":["L1"]})
    }

    #[test]
    fn personal_registration_ignores_scope_injection() {
        let mut reg = Registration::new("test".into()).unwrap();
        let mut body = input(0);
        body["capabilities"]["participant_shared_drafts"] = json!(true);
        body["capabilities"]["only_own"] = json!(false);
        reg.heartbeat(body, |page| {
            assert_eq!(page["capabilities"]["only_own"], true);
            assert!(page["capabilities"]
                .get("participant_shared_drafts")
                .is_none());
            Ok(healthy())
        })
        .unwrap();
        assert_eq!(reg.personal_claim().unwrap()["only_own"], true);
    }

    #[test]
    fn shared_claim_requires_both_measurements_and_current_host_confirmation() {
        let mut reg = Registration::new("test".into()).unwrap();
        reg.shared_drafts = true;
        let mut body = input(0);
        let mut ack = healthy();
        ack["participant_shared_drafts"] = json!(true);
        reg.heartbeat(body.clone(), |_| Ok(ack.clone())).unwrap();
        assert_eq!(reg.draft_claim(), Err(Error::NotReady));
        body["capabilities"]["selfcheck"]["result"]["checks"]["L1_MATHLIB"] = json!({"ok":true});
        for (key, value) in [
            ("participant_shared_drafts", Value::Null),
            ("selfcheck_confirmed", json!("b".repeat(32))),
            ("broadcasts", json!({"schedule":{"mode":"pause"}})),
        ] {
            let mut revoked = ack.clone();
            revoked[key] = value;
            reg.heartbeat(body.clone(), |_| Ok(revoked.clone()))
                .unwrap();
            assert_eq!(reg.draft_claim(), Err(Error::NotReady));
        }
        reg.heartbeat(body.clone(), |page| {
            assert_eq!(page["capabilities"]["only_own"], false);
            assert_eq!(page["capabilities"]["participant_shared_drafts"], true);
            Ok(ack.clone())
        })
        .unwrap();
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
        let claim = reg.draft_claim().unwrap();
        assert_eq!(claim["only_own"], false);
        assert_eq!(claim["kinds"], json!(["L1"]));
        assert!(claim.get("admission_token").is_none());
        for path in ["L1", "L1_MATHLIB"] {
            let mut failed = body.clone();
            failed["capabilities"]["selfcheck"]["result"]["checks"][path]["ok"] = json!(false);
            reg.heartbeat(failed, |_| Ok(ack.clone())).unwrap();
            assert_eq!(reg.draft_claim(), Err(Error::NotReady));
        }
    }

    #[test]
    fn healthy_status_needs_matching_local_l1_evidence() {
        let mut reg = Registration::new("test".into()).unwrap();
        let mut idle = input(0);
        idle["capabilities"]["selfcheck"]["result"] = Value::Null;
        reg.heartbeat(idle.clone(), |_| Ok(healthy())).unwrap();
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));

        let mut ack = healthy();
        ack["selfcheck_confirmed"] = Value::Null;
        reg.heartbeat(input(0), |_| Ok(ack.clone())).unwrap();
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
        ack["selfcheck_accepted"] = json!(CHECK);
        reg.heartbeat(input(0), |_| Ok(ack.clone())).unwrap();
        assert!(reg.personal_claim().is_ok());
        reg.heartbeat(idle.clone(), |_| Ok(healthy())).unwrap();
        assert!(reg.personal_claim().is_ok());

        // The Host can retain HEALTHY while it waits for a second failure.
        let mut failed = input(0);
        let next = "b".repeat(32);
        failed["capabilities"]["selfcheck"]["result"] =
            json!({"id":next,"checks":{"L1":{"ok":false}}});
        let mut reply = healthy();
        reply["selfcheck_confirmed"] = json!(next);
        reg.heartbeat(failed, |_| Ok(reply.clone())).unwrap();
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
        reg.heartbeat(idle, |_| Ok(healthy())).unwrap();
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));

        // A healthy response for another challenge is not a receipt.
        reg.heartbeat(input(0), |_| Ok(reply.clone())).unwrap();
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
        reg.heartbeat(input(0), |_| Ok(healthy())).unwrap();
        assert!(reg.personal_claim().is_ok());
    }

    #[test]
    fn undelivered_l1_failure_revokes_previous_confirmation() {
        let mut reg = Registration::new("test".into()).unwrap();
        reg.heartbeat(input(0), |_| Ok(healthy())).unwrap();
        assert!(reg.personal_claim().is_ok());

        let mut failed = input(0);
        failed["capabilities"]["selfcheck"]["result"] =
            json!({"id": "b".repeat(32), "checks": {"L1": {"ok": false}}});
        assert_eq!(
            reg.heartbeat(failed, |_| Err(Error::Transport)),
            Err(Error::Transport)
        );
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));

        // The Host still confirms the last success because it missed the failure.
        let mut idle = input(0);
        idle["capabilities"]["selfcheck"]["result"] = Value::Null;
        reg.heartbeat(idle, |_| Ok(healthy())).unwrap();
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
    }

    #[test]
    fn pressure_recovery_requires_new_host_confirmation() {
        use std::time::{Duration, Instant};
        let mut reg = Registration::new("test".into()).unwrap();
        let now = Instant::now();
        reg.heartbeat(input(0), |_| Ok(healthy())).unwrap();
        assert!(reg.personal_claim().is_ok());
        let read = |available_bytes| MemorySample {
            available_bytes: Some(available_bytes),
            ..Default::default()
        };
        assert_eq!(reg.sample_capacity(now, || read(1))["paused"], true);
        reg.heartbeat(input(0), |_| Ok(healthy())).unwrap();
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
        for i in 1..=3 {
            let status = reg.sample_capacity(now + Duration::from_secs(i), || read(4 << 30));
            assert_eq!(status["paused"], i < 3);
        }
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
        reg.heartbeat(input(0), |_| Ok(healthy())).unwrap();
        assert!(reg.personal_claim().is_ok());
    }

    #[test]
    fn final_reply_alone_activates_personal_claims() {
        let mut reg = Registration::new("test".into()).unwrap();
        let mut seen = Vec::new();
        let mut instance = Value::Null;
        reg.heartbeat(input(MAX_NAMES+1),|page|{
            let caps=&page["capabilities"];
            let batch=&caps["inventory_batch"];
            assert_eq!(batch["index"],seen.len());
            assert_eq!(batch["total"],2);
            assert_eq!(caps["only_own"],true);
            seen.push(caps["modules"].as_array().unwrap().len());
            if seen.len()==1 {
                instance=caps["selfcheck_instance"].clone();
                return Ok(json!({"ok":true,"worker_id":"test","inventory_batch":batch["id"],"selfcheck_generation":99}));
            }
            assert_eq!(caps["selfcheck_instance"],instance);
            Ok(healthy())
        }).unwrap();
        assert_eq!(seen, [MAX_NAMES, 1]);
        let job = reg.personal_claim().unwrap();
        assert_eq!(job["instance_id"], instance);
        assert_eq!(job["only_own"], true);
        assert_eq!(job["claim_id"].as_str().unwrap().len(), 32);
        assert_eq!(
            reg.heartbeat(input(MAX_NAMES + 1), |_| Ok(healthy())),
            Err(Error::MissingAck)
        );
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
    }

    #[test]
    fn legacy_or_pending_host_cannot_enable_claims() {
        let mut reg = Registration::new("test".into()).unwrap();
        for (key, value) in [
            ("selfcheck_generation", Value::Null),
            ("health_status", json!("SELFCHECK_PENDING")),
            ("effective_kinds", json!([])),
            ("broadcasts", json!({"schedule":{"mode":"pause"}})),
        ] {
            let mut reply = healthy();
            reply[key] = value;
            reg.heartbeat(input(1), |page| {
                assert!(page["capabilities"].get("inventory_batch").is_none());
                Ok(reply.clone())
            })
            .unwrap();
            assert_eq!(reg.personal_claim(), Err(Error::NotReady));
        }
    }

    #[test]
    fn retired_never_restarts_or_claims() {
        let mut reg = Registration::new("test".into()).unwrap();
        assert_eq!(
            reg.heartbeat(input(1), |_| Ok(json!({"selfcheck_retired":true}))),
            Err(Error::Retired)
        );
        assert_eq!(
            reg.heartbeat(input(1), |_| panic!("retired process sent a heartbeat")),
            Err(Error::Retired)
        );
        assert_eq!(reg.personal_claim(), Err(Error::Retired));
    }

    #[test]
    fn wire_limit_accounts_for_escaped_values_and_descriptor() {
        let mut payload = input(0);
        payload["capabilities"]["selfcheck"]["result"] = Value::Null;
        payload["capabilities"]["modules"] = json!(["A".repeat(110), "B".repeat(110)]);
        let id = "f".repeat(32);
        let parts = split(&mut payload, &id, 350).unwrap();
        assert_eq!(parts.len(), 2);
        for part in parts {
            payload["capabilities"]
                .as_object_mut()
                .unwrap()
                .extend(part);
            assert!(payload.to_string().len() <= 350);
        }
        assert_eq!(split(&mut payload, &id, 40), Err(Error::InvalidInventory));
    }
}
