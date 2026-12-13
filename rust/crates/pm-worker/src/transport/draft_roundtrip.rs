//! Exercise the same claim and completion path as the single-slot daemon.
use super::*;
use crate::lease::wire::{malformed_budgets, malformed_fingerprints};
use crate::personal::{run_draft, Outcome};

fn exchange(listener: &TcpListener, response: Value, epoch: i32) -> Value {
    let (route, body, stream) = read_request(listener);
    assert_eq!(route, "/api/verifiers/jobs/claim");
    assert_eq!(body["worker_id"], WORKER);
    assert_eq!(body["only_own"], true);
    reply(stream, response);
    let (route, completion, stream) = read_request(listener);
    assert_eq!(route, "/api/verifiers/jobs/fixture-job/complete");
    assert_eq!(completion["worker_id"], WORKER);
    assert_eq!(completion["lease_epoch"], epoch);
    assert!(!completion.to_string().contains(PROOF));
    reply(stream, json!({"ok":true}));
    completion
}

#[test]
fn invalid_draft_reports_once_and_releases_the_slot() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let host = open(
        &format!("http://{}", listener.local_addr().unwrap()),
        &dir.path().join("worker.sqlite"),
    );
    let stop = AtomicBool::new(false);
    let mut epoch = 1;
    let mut check = |mut bad: Value, field: &str| {
        bad["job"]["lease_epoch"] = json!(epoch);
        let next = claim(epoch + 1);
        let mut reg = registration();
        let mut executed = 0;
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let completion = exchange(&listener, bad, epoch);
                assert_eq!(completion["environment_verified"], false);
                let result = &completion["result"];
                assert_eq!(result["execution_class"], "TRANSPORT");
                assert_eq!(result["retryable"], true);
                assert_eq!(result["counts_toward_job_outcome"], false);
                assert_eq!(result["compiler_checked"], false);
                assert!(result["diagnostic"].as_str().unwrap().contains(field));
                if field == "remaining_seconds" {
                    let (route, _, stream) = read_request(&listener);
                    assert_eq!(route, "/api/verifiers/jobs/claim");
                    reply(stream, json!({"job":null}));
                }
                let valid = exchange(&listener, next, epoch + 1);
                assert_eq!(valid["result"]["ok"], true);
            });
            let rejected = run_draft(&host, &mut reg, &stop, |_, _| {
                panic!("bad {field} reached execution")
            });
            assert_eq!(rejected, Ok(Outcome::Confirmed), "{field} epoch {epoch}");
            assert!(host.pending_completions(WORKER).unwrap().is_empty());
            if field == "remaining_seconds" {
                assert_eq!(
                    run_draft(&host, &mut reg, &stop, |_, _| panic!(
                        "idle queue ran a job"
                    )),
                    Ok(Outcome::Idle)
                );
            }
            let accepted = run_draft(&host, &mut reg, &stop, |job, _| {
                assert_eq!(job.source, PROOF);
                assert_eq!(job.lease_epoch, epoch + 1);
                executed += 1;
                json!({"backend":"lean","ok":true,"guard_ok":true,"compiler_checked":true})
            });
            assert_eq!(
                accepted,
                Ok(Outcome::Confirmed),
                "valid epoch after {epoch}"
            );
            server.join().unwrap();
        });
        assert_eq!(executed, 1);
        assert!(host.pending_completions(WORKER).unwrap().is_empty());
        for e in [epoch, epoch + 1] {
            assert_eq!(
                host.completion_state(WORKER, JOB, e).unwrap(),
                Some(State::Confirmed)
            );
        }
        epoch += 2;
    };
    for profile in [None, Some(Value::Null), Some(json!("profile-1"))] {
        for field in ["overlay_modules", "required_imports", "required_modules"] {
            let mut bad = claim(1);
            bad["job"]
                .as_object_mut()
                .unwrap()
                .remove("overlay_profile");
            if let Some(p) = &profile {
                bad["job"]["overlay_profile"] = p.clone();
            }
            if profile.as_ref().is_some_and(Value::is_string) {
                bad["job"].as_object_mut().unwrap().remove(field);
                check(bad.clone(), field);
            }
            for v in [
                json!(null),
                json!("Mathlib"),
                json!({}),
                json!(1),
                json!([null]),
                json!([1]),
                json!([{}]),
                json!([[]]),
                json!(["Mathlib", null]),
            ] {
                bad["job"][field] = v;
                check(bad.clone(), field);
            }
        }
    }
    for v in [
        json!(null),
        json!("Mathlib"),
        json!([null]),
        json!([1]),
        json!([{}]),
        json!([[]]),
        json!(["Mathlib", null]),
    ] {
        let mut bad = claim(1);
        bad["job"]["allowed_imports"] = v;
        check(bad, "allowed_imports");
    }
    let mut missing = claim(1);
    missing["job"]
        .as_object_mut()
        .unwrap()
        .remove("allowed_imports");
    check(missing, "allowed_imports");
    for value in malformed_budgets() {
        let mut bad = claim(1);
        bad["job"]["remaining_seconds"] = value;
        check(bad, "remaining_seconds");
    }
    for (fp, baseline, field) in malformed_fingerprints() {
        let mut bad = claim(1);
        bad["job"]["environment_fingerprint"] = fp;
        if let Some(id) = baseline {
            bad["job"]["baseline_id"] = id;
        }
        check(bad, field);
    }
    assert_eq!(epoch, 1 + 104 * 2);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn unusable_claims_never_execute_or_send_a_completion() {
    let mut replies = vec![
        Value::Null,
        json!(false),
        json!(1),
        json!("bad response"),
        json!([]),
        json!({}),
    ];
    for job in [
        json!(false),
        json!(1),
        json!("bad job"),
        json!([]),
        json!(["bad job"]),
    ] {
        replies.push(json!({"job":job}));
    }
    for (name, values) in [
        ("job_id", json!([null, "", 1])),
        ("lease_epoch", json!([null, "1", true, -1])),
        ("lease_ttl", json!([null, "60", true, 0, -1])),
    ] {
        let mut missing = claim(1);
        missing["job"].as_object_mut().unwrap().remove(name);
        replies.push(missing);
        for value in values.as_array().unwrap() {
            let mut bad = claim(1);
            bad["job"][name] = value.clone();
            replies.push(bad);
        }
    }
    let mut wires: Vec<_> = replies.iter().map(Value::to_string).collect();
    for literal in [
        "Infinity".into(),
        "NaN".into(),
        format!("1{}", "0".repeat(1000)),
    ] {
        let original = claim(1).to_string();
        let wire = original.replace(r#""lease_ttl":30"#, &format!(r#""lease_ttl":{literal}"#));
        assert_ne!(original, wire);
        wires.push(wire);
    }
    assert_eq!(wires.len(), 29);
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = AtomicBool::new(false);
    let base = format!("http://{}", listener.local_addr().unwrap());
    for (index, wire) in wires.into_iter().enumerate() {
        // Each malformed fixture starts from epoch 1. Reuse that exact key
        // for the valid follow-up to expose any stale completion fence.
        let epoch = 1;
        let host = open(&base, &dir.path().join(format!("case-{index}.sqlite")));
        let mut reg = registration();
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (path, first, mut conn) = read_request(&listener);
                assert_eq!(path, "/api/verifiers/jobs/claim");
                write!(conn,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",wire.len(),wire).unwrap();
                drop(conn);
                let (next, second, conn) = read_request(&listener);
                assert_eq!(next, path);
                for body in [&first, &second] {
                    assert_eq!(body["claim_id"].as_str().unwrap().len(), 32);
                }
                assert_ne!(first["claim_id"], second["claim_id"]);
                reply(conn, json!({"job":null}));
                let completed = exchange(&listener, claim(epoch), epoch);
                assert_eq!(completed["result"]["ok"], true);
            });
            let mut run = || {
                run_draft(&host, &mut reg, &stop, |_, _| {
                    panic!("unusable lease executed")
                })
            };
            assert_eq!(run(), Err(Error::InvalidReply));
            assert_eq!(host.completion_state(WORKER, JOB, epoch).unwrap(), None);
            assert_eq!(run(), Ok(Outcome::Idle));
            // Same registration and journal. Only the third call can occupy the slot.
            assert_eq!(
                run_draft(&host, &mut reg, &stop, |job, _| {
                    assert_eq!(job.lease_epoch, epoch);
                    json!({"backend":"lean","ok":true,"guard_ok":true,"compiler_checked":true})
                }),
                Ok(Outcome::Confirmed)
            );
            server.join().unwrap();
        });
        assert!(host.pending_completions(WORKER).unwrap().is_empty());
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
