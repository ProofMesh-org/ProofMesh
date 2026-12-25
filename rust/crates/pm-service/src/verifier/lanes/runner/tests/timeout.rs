use super::*;
use pm_data::ProjectRunnerPreflight;

fn spec(kind: &str, timeout: u64) -> Value {
    json!({
        "runner_verification": "automatic",
        "runner_v1": {
            "runner_kind": kind,
            "timeout_secs": timeout,
            "resource_limits": {"max_memory_mb": 256, "max_cpus": 1, "max_output_bytes": 65536},
            "params": {"max_n": 1006, "candidate": {}}
        }
    })
}

#[test]
fn parity_rejects_invalid_timeouts_before_routing_and_assembly() {
    let routes = RunnerRoutes::from_config(true, None, &[]);
    let kinds = json!({"report": {"auto_verify_capability": "sample:holdout-check"}});
    for timeout in [0, 601, 86_400] {
        let work = spec("parity_725", timeout);
        for outcome in [
            routes.check_work("alpha", &work, &kinds),
            routes.check_delivery("alpha", &work, Some("sample:holdout-check"), "{}"),
            assemble_delivery_runner(sample_req("{}"), &work, "{}").map(|_| ()),
        ] {
            assert!(matches!(outcome, Err(DomainError::BadRequest(message))
                if message.contains("timeout_secs") && message.contains("1..=600")));
        }
    }
}

#[test]
fn preserves_accepted_timeouts_and_the_generic_limit_for_other_runners() {
    for (kind, timeout) in [
        ("parity_725", 1),
        ("parity_725", 600),
        ("lab_probe", 601),
        ("lab_probe", 86_400),
    ] {
        let job = assemble_delivery_runner(sample_req("{}"), &spec(kind, timeout), "{}")
            .unwrap()
            .unwrap();
        let parsed: Value = serde_json::from_str(&job.job_json).unwrap();
        assert_eq!(parsed["timeout_secs"], timeout);
    }
    for timeout in [0, 86_401] {
        assert!(matches!(
            frozen_runner(&spec("lab_probe", timeout)),
            Err(DomainError::BadRequest(message)) if message == "invalid work_spec.runner_v1.timeout_secs"
        ));
    }
}
