//! One personal L1 slot. The operator owns the isolated compiler environment.
use crate::{
    inventory::{Heartbeat, LocalInventory},
    lease::State,
    transport::Host,
    Error, Registration,
};
use pm_domain::ClaimedVerificationJob;
use pm_executor::{
    guard::MAX_PROOF_BYTES,
    verification::{Module, Verifier},
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub struct Personal<'a> {
    host: Host,
    reg: Registration,
    verifier: Verifier<'a>,
    checked: Option<Instant>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Idle,
    Paused,
    Confirmed,
    Duplicate,
}
impl<'a> Personal<'a> {
    pub fn new(host: Host, worker: String, verifier: Verifier<'a>) -> Result<Self, Error> {
        if worker.len() > 80
            || !worker
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !worker
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            || verifier.lake.is_none()
        {
            return Err(Error::Configuration);
        }
        if !host.pending_completions(&worker)?.is_empty() {
            return Err(Error::Unconfirmed);
        }
        Ok(Self {
            host,
            reg: Registration::new(worker)?,
            verifier,
            checked: None,
        })
    }
    fn heartbeat(&mut self, result: Option<&Value>) -> Result<Value, Error> {
        let mut hb = Heartbeat::for_registration(&self.reg, "none");
        hb.inventory = Some(inventory(&self.verifier));
        let check = hb.selfcheck.as_mut().ok_or(Error::Configuration)?;
        check.start = self.checked.is_none() && result.is_none();
        check.result = result;
        let mut payload = hb.payload()?;
        // No overlay or shared lanes are available to this process.
        payload["capabilities"]["overlay_profiles"] = json!({});
        let reply = self.host.heartbeat(&mut self.reg, payload)?;
        if reply["protocol_version"] != 1 {
            return Err(Error::InvalidReply);
        }
        Ok(reply)
    }
    pub fn tick(&mut self, stop: &AtomicBool) -> Result<Outcome, Error> {
        if stop.load(Ordering::Acquire) {
            return Ok(Outcome::Paused);
        }
        if !self.host.pending_completions(&self.reg.worker)?.is_empty() {
            return Err(Error::Unconfirmed);
        }
        if self
            .checked
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(900))
        {
            self.checked = None;
        }
        let reply = self.heartbeat(None)?;
        if self.reg.pressure.paused() || reply["broadcasts"]["schedule"]["mode"] == "pause" {
            return Ok(Outcome::Paused);
        }
        if self.checked.is_none() || !self.reg.ready {
            self.checked = None;
            let challenge = &reply["selfcheck_challenge"];
            let plan = challenge["environments"]
                .as_object()
                .ok_or(Error::InvalidReply)?;
            let env = &challenge["environments"]["L1"];
            let identity = inventory(&self.verifier).environment_id()?;
            let toolchain = self.verifier.baseline.lean_toolchain;
            let id = challenge["id"]
                .as_str()
                .filter(|s| {
                    s.len() == 32
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
                .ok_or(Error::InvalidReply)?;
            if plan.len() != 1
                || env["backend"] != "lean"
                || env["instance"] != self.reg.instance
                || env["sandbox"] != "none"
                || env["toolchain"] != toolchain
                || env["environment_id"] != identity
                || env["imports"] != json!(["Lean"])
                || !env["baseline"].is_null()
                || !env["mathlib_rev"].is_null()
            {
                return Err(Error::InvalidReply);
            }
            let started = Instant::now();
            let measured = self.verifier.check_environment(&["Lean"], stop);
            let result = json!({"id":id,"checks":{"L1":{"ok":measured.is_ok(),"execution_class":measured.as_ref().err().map(|e|e.as_str()),"duration_ms":started.elapsed().as_millis() as u64,"local_environment_id":identity,"lean_version":measured.as_ref().ok(),"reported_toolchain":toolchain}}});
            self.heartbeat(Some(&result))?;
            if measured.is_err() || !self.reg.ready {
                return Err(Error::NotReady);
            }
            self.checked = Some(started);
        }
        if stop.load(Ordering::Acquire) {
            return Ok(Outcome::Paused);
        }
        let Some(mut lease) = self.host.claim_personal(&mut self.reg)? else {
            return Ok(Outcome::Idle);
        };
        match lease.state(Instant::now()) {
            State::Confirmed => return Ok(Outcome::Duplicate),
            State::Unconfirmed => return Err(Error::Unconfirmed),
            State::Lost => return Err(Error::NotReady),
            State::Running => {}
        }
        let job = lease.job().clone();
        let report = self
            .host
            .supervise(&mut lease, stop, |flag| execute(&self.verifier, &job, flag))?;
        if stop.load(Ordering::Acquire) {
            lease.cancel();
            return Err(Error::NotReady);
        }
        if let Err(error) = self.host.complete(&mut lease, report) {
            if !self.host.pending_completions(&self.reg.worker)?.is_empty() {
                return Err(Error::Unconfirmed);
            }
            return Err(error);
        }
        Ok(Outcome::Confirmed)
    }
}
fn inventory<'a>(v: &Verifier<'a>) -> LocalInventory<'a> {
    LocalInventory {
        toolchain: Some(v.baseline.lean_toolchain),
        mathlib_available: Some(false),
        modules: Some(&[]),
        module_builds: Some(&[]),
        ..Default::default()
    }
}
fn execute(v: &Verifier<'_>, job: &ClaimedVerificationJob, stop: &AtomicBool) -> Value {
    let unsupported = || json!({"ok":false,"backend":"lean","guard_ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","diagnostic":"verifier dependency missing: unsupported personal job","duration_ms":0});
    let Some(sig) = job.expected_signature.as_deref() else {
        return unsupported();
    };
    if job.memory_tier != "8g"
        || job.source.len() > MAX_PROOF_BYTES
        || !job.overlay_modules.is_empty()
        || job.overlay_profile.is_some()
        || !job.required_modules.is_empty()
        || !job.required_imports.is_empty()
        || job.audit_target.is_some()
        || !job.allowed_imports.is_empty()
    {
        return unsupported();
    }
    let module = Module {
        source: &job.source,
        signatures: &[sig],
        allowed_imports: &BTreeSet::new(),
        target_module: job.target_module.as_deref(),
    };
    let start = Instant::now();
    let (ok, guard, checked, class, diagnostic, digest) = if job.allow_sorry {
        let r = v.verify_template(&module, stop);
        (
            r.elaborated,
            r.guard_ok,
            r.compiler_checked,
            r.execution_class,
            r.diagnostic,
            r.lean_error_digest,
        )
    } else {
        let r = v.verify(&module, stop);
        (
            r.ok,
            r.guard_ok,
            r.compiler_checked,
            r.execution_class,
            r.diagnostic,
            r.lean_error_digest,
        )
    };
    let fact = match (checked, ok, job.allow_sorry) {
        (false, _, _) => "",
        (true, false, _) => "Lean rejected the generated source",
        (true, true, true) => "Lean elaborated a draft with placeholders permitted",
        _ => "Lean compiled the frozen theorem",
    };
    json!({"ok":ok,"guard_ok":guard,"compiler_checked":checked,"backend":"lean","execution_class":class.map(|c|c.as_str()),"diagnostic":diagnostic,"lean_error_digest":digest,"verifiable_fact":fact,"duration_ms":start.elapsed().as_millis() as u64,"errors":if ok{vec![]}else{vec![diagnostic.as_str()]}})
}
