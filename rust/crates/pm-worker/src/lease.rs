//! Personal draft lease lifecycle. The caller owns I/O and keeps the original
//! claim request until the Host reply is known. Never retry ambiguous POSTs.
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
            || job.job_id.is_empty()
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
}
