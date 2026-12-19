//! Personal draft lease lifecycle. The caller owns I/O and keeps the original
//! claim request until the Host reply is known. Never retry ambiguous POSTs.
mod execution;
#[cfg(target_os = "linux")]
pub(crate) mod wire;
use crate::{Error, Registration};
use pm_domain::ClaimedVerificationJob;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Lost,
    /// A completion was handed to the transport. Reconcile before any retry.
    Unconfirmed,
    Confirmed,
}

pub struct Lease {
    job: ClaimedVerificationJob,
    deadline: Instant,
    state: State,
}

impl Registration {
    /// Use the monotonic instant captured before dispatch, so time spent on the
    /// wire never extends a lease. This API only accepts non-waiting L1 drafts.
    pub fn accept_claim(
        &mut self,
        reply: &Value,
        sent: Instant,
        now: Instant,
    ) -> Result<Option<Lease>, Error> {
        if reply["selfcheck_retired"] == true {
            self.retired = true;
            self.ready = false;
        }
        if self.retired {
            return Err(Error::Retired);
        }
        if !self.ready {
            return Err(Error::NotReady);
        }
        let raw = reply.get("job").ok_or(Error::InvalidReply)?;
        if raw.is_null() {
            return Ok(None);
        }
        let job: ClaimedVerificationJob =
            serde_json::from_value(raw.clone()).map_err(|_| Error::InvalidReply)?;
        let ttl = raw["lease_ttl"]
            .as_f64()
            .filter(|s| *s > 0.0 && *s <= 86400.0)
            .ok_or(Error::InvalidReply)?;
        let deadline = sent
            .checked_add(Duration::from_secs_f64(ttl))
            .ok_or(Error::InvalidReply)?;
        if job.worker_id != self.worker
            || !crate::valid_path_segment(&job.job_id)
            || job.kind != "L1"
            || job.job_class != "SHORT"
            || job.trust_tier != "DRAFT"
            || job.backend != "lean"
            || job.lease_epoch <= 0
            || !job.lease_expires_at.is_finite()
            || job.lease_expires_at <= 0.0
            || sent > now
            || deadline <= now
        {
            return Err(Error::InvalidReply);
        }
        Ok(Some(Lease {
            job,
            deadline,
            state: State::Running,
        }))
    }
}

impl Lease {
    pub fn job(&self) -> &ClaimedVerificationJob {
        &self.job
    }
    pub fn state(&mut self, now: Instant) -> State {
        if self.state == State::Running && now >= self.deadline {
            self.state = State::Lost;
        }
        self.state
    }
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }
    pub(crate) fn restore_completion(&mut self, state: State) {
        debug_assert!(matches!(state, State::Unconfirmed | State::Confirmed));
        self.state = state;
    }
    pub fn cancel(&mut self) {
        if self.state == State::Running {
            self.state = State::Lost;
        }
    }
    pub fn heartbeat(&mut self, now: Instant) -> Result<Value, Error> {
        if self.state(now) != State::Running {
            return Err(Error::NotReady);
        }
        Ok(json!({"worker_id":self.job.worker_id,"lease_epoch":self.job.lease_epoch}))
    }
    /// A transient transport error does not renew the lease. Only a matching
    /// response from the outstanding heartbeat may advance the deadline.
    pub fn renewed(
        &mut self,
        status: u16,
        reply: &Value,
        sent: Instant,
        now: Instant,
    ) -> Result<(), Error> {
        if matches!(status, 403 | 404 | 409) {
            self.cancel();
        }
        if self.state(now) != State::Running {
            return Err(Error::NotReady);
        }
        if status != 200 {
            return Err(Error::Transport);
        }
        let expiry = reply["lease_expires_at"]
            .as_f64()
            .ok_or(Error::InvalidReply)?;
        let delta = expiry - self.job.lease_expires_at;
        if reply["ok"] != true || sent > now || !(0.0..=86400.0).contains(&delta) {
            return Err(Error::InvalidReply);
        }
        self.deadline = self
            .deadline
            .checked_add(Duration::from_secs_f64(delta))
            .ok_or(Error::InvalidReply)?;
        self.job.lease_expires_at = expiry;
        Ok(())
    }
    pub fn begin_completion(&mut self, now: Instant, result: Value) -> Result<Value, Error> {
        let mut body = self.heartbeat(now)?;
        if result["backend"] != "lean"
            || !result["guard_ok"].is_boolean()
            || !result["compiler_checked"].is_boolean()
            || !result["ok"].is_boolean()
            || (result["ok"] == true
                && (result["guard_ok"] != true || result["compiler_checked"] != true))
        {
            return Err(Error::InvalidReply);
        }
        if result["failure_stage"] == "wire" && result["execution_class"] == "TRANSPORT" {
            body["environment_verified"] = json!(false);
            body["environment_fingerprint"] = Value::Null;
        }
        body["result"] = result;
        self.state = State::Unconfirmed;
        Ok(body)
    }
    pub fn acknowledge(&mut self, reply: &Value) -> Result<(), Error> {
        if !matches!(self.state, State::Unconfirmed | State::Confirmed) || reply["ok"] != true {
            return Err(Error::InvalidReply);
        }
        self.state = State::Confirmed;
        Ok(())
    }
    pub(crate) fn abort_completion(&mut self) {
        if self.state == State::Unconfirmed {
            self.state = State::Lost;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn assigned(now: Instant) -> Lease {
        let mut reg = Registration::new("fixture".into()).unwrap();
        reg.ready = true;
        let job = ClaimedVerificationJob {
            job_id: "demo".into(),
            worker_id: "fixture".into(),
            kind: "L1".into(),
            job_class: "SHORT".into(),
            backend: "lean".into(),
            trust_tier: "DRAFT".into(),
            lease_epoch: 4,
            lease_expires_at: 105.0,
            ..Default::default()
        };
        let mut raw = json!({"job":job});
        raw["job"]["lease_ttl"] = json!(5);
        reg.accept_claim(&raw, now, now).unwrap().unwrap()
    }
    #[test]
    fn malformed_claim_envelopes_never_create_a_lease_or_block_the_next_claim() {
        let now = Instant::now();
        let mut reg = Registration::new("fixture".into()).unwrap();
        reg.ready = true;
        let mut job = json!(assigned(now).job());
        job["lease_ttl"] = json!(60);
        let valid = json!({"job":job});
        let mut reject = |bad: Value| {
            assert!(
                matches!(reg.accept_claim(&bad, now, now), Err(Error::InvalidReply)),
                "{bad}"
            );
            assert!(reg
                .accept_claim(&json!({"job":null}), now, now)
                .unwrap()
                .is_none());
            assert!(reg.accept_claim(&valid, now, now).unwrap().is_some());
        };
        for bad in [
            Value::Null,
            json!(false),
            json!(1),
            json!("bad response"),
            json!([]),
            json!({}),
        ] {
            reject(bad);
        }
        for bad in [
            json!(false),
            json!(1),
            json!("bad job"),
            json!([]),
            json!(["bad job"]),
        ] {
            reject(json!({"job":bad}));
        }
        for (key, values) in [
            ("job_id", json!([null, "", 1])),
            ("lease_epoch", json!([null, "1", true, -1])),
            ("lease_ttl", json!([null, "60", true, 0, -1, 86401])),
        ] {
            let mut missing = valid.clone();
            missing["job"].as_object_mut().unwrap().remove(key);
            reject(missing);
            for value in values.as_array().unwrap() {
                let mut bad = valid.clone();
                bad["job"][key] = value.clone();
                reject(bad);
            }
        }
        // With arbitrary_precision a very large integer survives JSON decoding.
        let wire = valid.to_string();
        assert!(wire.contains(r#""lease_ttl":60"#));
        for number in ["Infinity", "NaN"] {
            let bad = wire.replace(r#""lease_ttl":60"#, &format!(r#""lease_ttl":{number}"#));
            assert!(serde_json::from_str::<Value>(&bad).is_err());
        }
        let huge = wire.replace(
            r#""lease_ttl":60"#,
            &format!(r#""lease_ttl":1{}"#, "0".repeat(1000)),
        );
        if let Ok(parsed) = serde_json::from_str::<Value>(&huge) {
            reject(parsed);
        }
    }

    #[test]
    fn claims_reject_wrong_identity_scope_and_late_delivery() {
        let now = Instant::now();
        let mut reg = Registration::new("fixture".into()).unwrap();
        reg.ready = true;
        let mut raw = json!({"job":assigned(now).job()});
        raw["job"]["lease_ttl"] = json!(1);
        for (key, value) in [
            ("worker_id", json!("other")),
            ("lease_epoch", json!(0)),
            ("trust_tier", json!("AUTHORITATIVE")),
            ("kind", json!("L2")),
            ("job_class", json!("LONG")),
        ] {
            let mut invalid = raw.clone();
            invalid["job"][key] = value;
            assert!(matches!(
                reg.accept_claim(&invalid, now, now),
                Err(Error::InvalidReply)
            ));
        }
        assert!(matches!(
            reg.accept_claim(&raw, now, now + Duration::from_secs(1)),
            Err(Error::InvalidReply)
        ));
        assert!(matches!(
            reg.accept_claim(&json!({"job":null,"selfcheck_retired":true}), now, now),
            Err(Error::Retired)
        ));
        assert_eq!(reg.personal_claim(), Err(Error::Retired));
    }

    #[test]
    fn claims_reject_job_ids_that_cannot_be_transport_path_segments() {
        let now = Instant::now();
        let mut reg = Registration::new("fixture".into()).unwrap();
        reg.ready = true;
        let mut raw = json!({"job":assigned(now).job()});
        raw["job"]["lease_ttl"] = json!(1);
        for job_id in ["", ".", "..", "nested/job", r"nested\job"] {
            let mut invalid = raw.clone();
            invalid["job"]["job_id"] = json!(job_id);
            assert!(matches!(
                reg.accept_claim(&invalid, now, now),
                Err(Error::InvalidReply)
            ));
        }
    }

    #[test]
    fn timeout_and_conflicts_prevent_writeback() {
        let now = Instant::now();
        let mut lease = assigned(now);
        assert_eq!(lease.heartbeat(now).unwrap()["lease_epoch"], 4);
        assert_eq!(
            lease.renewed(503, &Value::Null, now, now),
            Err(Error::Transport)
        );
        assert_eq!(lease.state(now + Duration::from_secs(5)), State::Lost);
        assert!(lease.heartbeat(now).is_err());
        for code in [403, 404, 409] {
            let mut lease = assigned(now);
            assert!(lease.renewed(code, &Value::Null, now, now).is_err());
            assert_eq!(lease.state(now), State::Lost);
        }
    }
    #[test]
    fn lost_receipt_is_never_blindly_replayed() {
        let now = Instant::now();
        let mut lease = assigned(now);
        lease
            .renewed(200, &json!({"ok":true,"lease_expires_at":110}), now, now)
            .unwrap();
        let later = now + Duration::from_secs(6);
        let mut result =
            json!({"ok":true,"guard_ok":true,"backend":"lean","compiler_checked":false});
        assert!(lease.begin_completion(later, result.clone()).is_err());
        result["compiler_checked"] = json!(true);
        assert_eq!(
            lease.begin_completion(later, result.clone()).unwrap()["lease_epoch"],
            4
        );
        assert!(lease.begin_completion(later, result).is_err());
        assert!(lease.acknowledge(&Value::Null).is_err());
        assert_eq!(lease.state(later), State::Unconfirmed);
        for _ in 0..2 {
            lease.acknowledge(&json!({"ok":true})).unwrap();
        }
        assert_eq!(lease.state(later), State::Confirmed);
    }

    #[test]
    fn successful_renewal_extends_execution_and_stop_prevents_start() {
        use std::sync::{atomic::AtomicBool, mpsc};
        let stop = AtomicBool::new(false);
        let mut lease = assigned(Instant::now());
        lease.deadline = Instant::now() + Duration::from_millis(600);
        let (tx, rx) = mpsc::channel();
        let mut calls = 0;
        let result = execution::supervise(
            &mut lease,
            &stop,
            move |_| rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            |l| {
                calls += 1;
                if calls == 1 {
                    return Err(Error::Transport);
                }
                let now = Instant::now();
                l.renewed(200, &json!({"ok":true,"lease_expires_at":110}), now, now)?;
                tx.send(42).unwrap();
                Ok(())
            },
        );
        assert_eq!(result, Ok(42));
        assert_eq!(
            lease.state(Instant::now() + Duration::from_secs(1)),
            State::Running
        );
        let stopped = AtomicBool::new(true);
        assert_eq!(
            execution::supervise(
                &mut lease,
                &stopped,
                |_| panic!("started after stop"),
                |_| panic!()
            ),
            Err::<(), _>(Error::NotReady)
        );
        assert_eq!(lease.state(Instant::now()), State::Lost);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lease_loss_cancels_real_process_even_during_blocked_renewal() {
        use std::{
            ffi::OsStr,
            path::Path,
            sync::{atomic::AtomicBool, mpsc},
        };
        for blocked in [false, true] {
            let mut lease = assigned(Instant::now());
            lease.deadline = Instant::now() + Duration::from_millis(600);
            let (tx, rx) = mpsc::channel();
            let result = execution::supervise(
                &mut lease,
                &AtomicBool::new(false),
                move |cancel| {
                    let output = pm_executor::run(
                        Path::new("/bin/sleep"),
                        &[OsStr::new("10")],
                        Path::new("/"),
                        &[],
                        pm_executor::Limits {
                            timeout: Duration::from_secs(5),
                            output_bytes: 1024,
                            address_space_bytes: 256 << 20,
                        },
                        cancel,
                    )
                    .unwrap();
                    tx.send(matches!(
                        output.termination,
                        pm_executor::Termination::Cancelled
                    ))
                    .unwrap();
                },
                |l| {
                    if blocked {
                        // The executor must stop before this transport call returns.
                        assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap());
                        Err(Error::Transport)
                    } else {
                        let now = Instant::now();
                        l.renewed(409, &Value::Null, now, now)
                    }
                },
            );
            assert_eq!(result, Err(Error::NotReady));
            if !blocked {
                assert!(rx.try_recv().unwrap());
            }
            assert_eq!(lease.state(Instant::now()), State::Lost);
            assert!(lease
                .begin_completion(
                    Instant::now(),
                    json!({"backend":"lean","compiler_checked":true,"guard_ok":true,"ok":true})
                )
                .is_err());
        }
    }

    #[test]
    fn operator_stop_and_failed_execution_fence_completion() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = AtomicBool::new(false);
        let mut lease = assigned(Instant::now());
        let result = execution::supervise(
            &mut lease,
            &stop,
            |flag| {
                stop.store(true, Ordering::Release);
                let end = Instant::now() + Duration::from_secs(2);
                while !flag.load(Ordering::Acquire) && Instant::now() < end {
                    std::thread::park_timeout(Duration::from_millis(5));
                }
                flag.load(Ordering::Acquire)
            },
            |_| Err(Error::Transport),
        );
        assert_eq!(result, Err(Error::NotReady));
        assert_eq!(lease.state(Instant::now()), State::Lost);
        let mut lease = assigned(Instant::now());
        let failed: Result<(), _> = execution::supervise(
            &mut lease,
            &AtomicBool::new(false),
            |_| panic!("synthetic failure"),
            |_| panic!("unexpected renewal"),
        );
        assert_eq!(failed, Err(Error::NotReady));
        assert_eq!(lease.state(Instant::now()), State::Lost);
    }
}
