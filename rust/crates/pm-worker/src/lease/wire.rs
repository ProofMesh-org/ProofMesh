//! A malformed verification input is reportable only under a validated draft lease.
use super::*;

fn list(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

fn invalid_input(raw: &Value) -> Option<&'static str> {
    for field in [
        "allowed_imports",
        "overlay_modules",
        "required_imports",
        "required_modules",
    ] {
        if !list(&raw[field]) {
            return Some(field);
        }
    }
    if !raw["source"].is_string() {
        return Some("source");
    }
    if !raw["allow_sorry"].is_boolean() {
        return Some("allow_sorry");
    }
    for field in ["target_module", "expected_signature"] {
        if !raw
            .get(field)
            .is_some_and(|value| value.is_null() || value.is_string())
        {
            return Some(field);
        }
    }
    if !raw["remaining_seconds"].is_null()
        && !raw["remaining_seconds"]
            .as_f64()
            .is_some_and(|n| (0.0..=9_223_372_036.).contains(&n))
    {
        return Some("remaining_seconds");
    }
    let fp = &raw["environment_fingerprint"];
    if !fp.is_null() {
        let Some(obj) = fp.as_object() else {
            return Some("environment_fingerprint");
        };
        if !obj.is_empty() {
            if !raw["baseline_id"].as_str().is_some_and(|s| !s.is_empty()) {
                return Some("baseline_id");
            }
            if obj.get("module_builds").is_some_and(|v| !list(v)) {
                return Some("environment_fingerprint.module_builds");
            }
            // The native draft runner cannot attest a job-specific environment.
            return Some("environment_fingerprint");
        }
    }
    None
}

impl Registration {
    pub(crate) fn decode_draft(
        &mut self,
        reply: &Value,
        sent: Instant,
        now: Instant,
    ) -> Result<Option<(Lease, Option<&'static str>)>, Error> {
        let raw = &reply["job"];
        if reply["selfcheck_retired"] == true || !raw.is_object() {
            return self
                .accept_claim(reply, sent, now)
                .map(|v| v.map(|l| (l, None)));
        }
        let Some(field) = invalid_input(raw) else {
            return self
                .accept_claim(reply, sent, now)
                .map(|v| v.map(|l| (l, None)));
        };
        // Retain the original ownership, scope, identity, epoch and deadline fields.
        // Discard all compiler inputs. Only the internal daemon sees this lease.
        let mut envelope = raw.clone();
        for name in [
            "allowed_imports",
            "overlay_modules",
            "required_imports",
            "required_modules",
        ] {
            envelope[name] = json!([]);
        }
        envelope["source"] = json!("");
        envelope["allow_sorry"] = json!(false);
        for name in ["target_module", "expected_signature"] {
            envelope[name] = Value::Null;
        }
        self.accept_claim(&json!({"job":envelope}), sent, now)
            .map(|v| v.map(|l| (l, Some(field))))
    }
}

pub(crate) fn failure(field: &str) -> Value {
    let message = format!("unsupported or malformed verification input: {field}");
    json!({"ok":false,"backend":"lean","guard_ok":true,"compiler_checked":false,
           "execution_class":"TRANSPORT","retryable":true,"counts_toward_job_outcome":false,
           "duration_ms":0,"failure_stage":"wire","failure_source":"worker",
           "errors":[message],"diagnostic":message})
}

#[cfg(test)]
pub(crate) fn malformed_budgets() -> [Value; 6] {
    let huge = serde_json::from_str(&format!("1{}", "0".repeat(1000))).unwrap();
    [
        json!("60"),
        json!(true),
        json!([]),
        json!({}),
        json!(-1),
        huge,
    ]
}

#[cfg(test)]
pub(crate) fn malformed_fingerprints() -> [(Value, Option<Value>, &'static str); 6] {
    [
        (
            json!("bad fingerprint"),
            Some(json!("base-1")),
            "environment_fingerprint",
        ),
        (json!([]), Some(json!("base-1")), "environment_fingerprint"),
        (json!(1), Some(json!("base-1")), "environment_fingerprint"),
        (
            json!({"toolchain":"lean-v1","module_builds":[]}),
            None,
            "baseline_id",
        ),
        (
            json!({"toolchain":"lean-v1","module_builds":[]}),
            Some(Value::Null),
            "baseline_id",
        ),
        (
            json!({"toolchain":"lean-v1","module_builds":[{}]}),
            Some(json!("base-1")),
            "environment_fingerprint.module_builds",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Registration, Value) {
        let mut reg = Registration::new("fixture".into()).unwrap();
        reg.ready = true;
        let mut job = json!(ClaimedVerificationJob {
            job_id: "sample".into(),
            worker_id: "fixture".into(),
            kind: "L1".into(),
            backend: "lean".into(),
            job_class: "SHORT".into(),
            memory_tier: "8g".into(),
            trust_tier: "DRAFT".into(),
            source: "private-canary".into(),
            lease_epoch: 1,
            lease_expires_at: 1000.,
            ..Default::default()
        });
        job["lease_ttl"] = json!(60);
        (reg, json!({"job":job}))
    }
    fn check(reg: &mut Registration, bad: &Value, valid: &Value, key: &str) {
        let now = Instant::now();
        let (mut lease, field) = reg.decode_draft(bad, now, now).unwrap().unwrap();
        assert_eq!(field, Some(key));
        assert!(lease.job().source.is_empty());
        let report = lease
            .begin_completion(now, failure(field.unwrap()))
            .unwrap();
        assert_eq!(report["lease_epoch"], 1);
        assert_eq!(report["environment_verified"], false);
        let result = &report["result"];
        assert_eq!(result["execution_class"], "TRANSPORT");
        assert_eq!(result["retryable"], true);
        assert_eq!(result["counts_toward_job_outcome"], false);
        assert_eq!(result["compiler_checked"], false);
        assert_eq!(result["guard_ok"], true);
        assert!(result["diagnostic"].as_str().unwrap().contains(key));
        assert!(!report.to_string().contains("private-canary"));
        assert!(lease.begin_completion(now, failure(key)).is_err());
        lease.acknowledge(&json!({"ok":true})).unwrap();
        let (next, invalid) = reg.decode_draft(valid, now, now).unwrap().unwrap();
        assert!(invalid.is_none());
        assert_eq!(next.job().source, "private-canary");
    }
    #[test]
    fn valid_extension_lists_are_accepted_together_with_each_profile() {
        for profile in [None, Some(Value::Null), Some(json!("profile-1"))] {
            for modules in [json!([]), json!(["Mathlib"])] {
                let (_, mut reply) = fixture();
                let job = reply["job"].as_object_mut().unwrap();
                job.remove("overlay_profile");
                if let Some(value) = &profile {
                    job.insert("overlay_profile".into(), value.clone());
                }
                for name in ["overlay_modules", "required_imports", "required_modules"] {
                    job.insert(name.into(), modules.clone());
                }
                assert_eq!(invalid_input(&reply["job"]), None, "{profile:?} {modules}");
            }
        }
    }

    #[test]
    fn malformed_lists_report_fields_and_do_not_poison_following_jobs() {
        let (mut reg, valid) = fixture();
        for profile in [None, Some(Value::Null), Some(json!("profile-1"))] {
            for field in [
                "overlay_modules",
                "required_imports",
                "required_modules",
                "allowed_imports",
            ] {
                let mut bad = valid.clone();
                match &profile {
                    Some(v) => bad["job"]["overlay_profile"] = v.clone(),
                    None => {
                        bad["job"]
                            .as_object_mut()
                            .unwrap()
                            .remove("overlay_profile");
                    }
                }
                bad["job"].as_object_mut().unwrap().remove(field);
                check(&mut reg, &bad, &valid, field);
                for value in [
                    Value::Null,
                    json!("Mathlib"),
                    json!({}),
                    json!(1),
                    json!([null]),
                    json!([1]),
                    json!([{}]),
                    json!([[]]),
                    json!(["Mathlib", null]),
                ] {
                    bad["job"][field] = value;
                    check(&mut reg, &bad, &valid, field);
                }
                for value in [json!([]), json!(["Mathlib"])] {
                    bad["job"][field] = value;
                    assert_eq!(invalid_input(&bad["job"]), None);
                }
            }
        }
    }
    #[test]
    fn malformed_budget_and_fingerprint_diagnostics() {
        let (mut reg, valid) = fixture();
        for value in malformed_budgets() {
            let mut bad = valid.clone();
            bad["job"]["remaining_seconds"] = value;
            check(&mut reg, &bad, &valid, "remaining_seconds");
        }
        for (fp, baseline, field) in malformed_fingerprints() {
            let mut bad = valid.clone();
            bad["job"]["environment_fingerprint"] = fp;
            if let Some(id) = baseline {
                bad["job"]["baseline_id"] = id;
            }
            check(&mut reg, &bad, &valid, field);
        }
    }

    #[test]
    fn malformed_input_cannot_authorize_a_foreign_or_expired_receipt() {
        let (mut reg, valid) = fixture();
        let now = Instant::now();
        for (key, value) in [
            ("worker_id", json!("foreign")),
            ("job_id", json!("../bad")),
            ("trust_tier", json!("AUTHORITATIVE")),
            ("lease_epoch", json!(0)),
            ("lease_ttl", json!(-1)),
            ("kind", json!("AXIOMS")),
        ] {
            let mut bad = valid.clone();
            bad["job"]["allowed_imports"] = Value::Null;
            bad["job"][key] = value;
            assert!(matches!(
                reg.decode_draft(&bad, now, now),
                Err(Error::InvalidReply)
            ));
        }
        let mut bad = valid.clone();
        bad["job"]["allowed_imports"] = Value::Null;
        assert!(matches!(
            reg.decode_draft(&bad, now, now + Duration::from_secs(60)),
            Err(Error::InvalidReply)
        ));
    }
}
