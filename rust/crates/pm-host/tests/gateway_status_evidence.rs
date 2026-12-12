//! Local CLI to Goldbach receipt recovery, with synthetic evidence only.
#![cfg(unix)]

use pm_domain::goldbach_receipt::{reconcile_observation, submit_key, Observation, Recovery};
use pm_domain::goldbach_retry::{record_failure, Backoff, Decision, Failure};
use pm_domain::goldbach_sync::ExternalState;
use pm_host::gateway_status::{read_status, StatusError};
use serde_json::{json, Value};
use std::{
    fs::{self, DirBuilder, Permissions},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    time::{Duration, Instant},
};

const GAP: &str = "L-demo";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("status-evidence-{}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let fixture = Self(root);
        // Finish writing and close the sole executable before any parallel spawn.
        let exe = fixture.0.join("simulated-cli");
        fs::write(
            &exe,
            r#"#!/bin/sh
set -eu
test "$#" = 2
test "$1" = status
test "$2" = --json
IFS= read -r reply < response
printf '%s\n' "$reply"
case "$PWD" in
    */timeout) exec /bin/sleep 5 ;;
    */refused) exit 9 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(exe, Permissions::from_mode(0o500)).unwrap();
        fixture
    }

    fn check(
        &self,
        name: &str,
        reply: impl std::fmt::Display,
        requested: &Value,
        expected: Result<Option<Recovery>, StatusError>,
    ) {
        let directory = self.0.join(name);
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("response"), format!("{reply}\n")).unwrap();
        let timeout = if name == "timeout" {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(3)
        };
        let artifact = "a".repeat(64);
        let key = submit_key(GAP, &artifact).unwrap();
        let observe = |outbox: &mut Value, jobs: &mut Value, now| -> Result<_, StatusError> {
            let status = read_status(&self.0.join("simulated-cli"), &directory, timeout)?;
            assert!(status.get("diagnostic").is_none());
            assert!(status.get("requested").is_none());
            // Upload evidence alone cannot establish a catalogue verdict.
            assert_eq!(ExternalState::parse(&status), Some(ExternalState::Unknown));
            Ok(reconcile_observation(
                outbox,
                jobs,
                &key,
                now,
                Observation {
                    status: &status,
                    requested,
                },
            ))
        };
        for state in ["DISPATCHING", "FAILED_RETRYABLE"] {
            let mut outbox = json!({
                "schema_version": 1, "stats": {"reconciled": 3, "reconciled_from_recovery": 1},
                "entries": { (key.clone()): {
                    "task_id": GAP, "action": "submit", "state": state, "attempts": 1,
                    "idempotency_key": key, "artifact_sha256": artifact, "submission_uuid": "fixture-1",
                    "updated_at": 2.0, "remote_ref": "", "history": [],
                    "payload": {"head": HEAD, "version": 4, "submit_format": "source"}
                }}
            });
            let mut jobs = json!({"jobs": { (GAP): {
                "state": "submitting", "account": "Team", "submission_id": "", "previous_id": "old",
                "outbox_key": key, "outbox_uuid": "fixture-1", "updated": 1.0, "failures": 2,
                "head": HEAD, "version": 4, "submit_format": "source"
            }}});
            let before = (outbox.clone(), jobs.clone());
            let start = Instant::now();
            let outcome = observe(&mut outbox, &mut jobs, 3.0);
            assert_eq!(outcome, expected, "{name} / {state}");
            if name == "timeout" {
                assert!(start.elapsed() >= timeout && start.elapsed() < Duration::from_secs(2));
            }
            if expected != Ok(Some(Recovery::Recorded)) {
                if state == "DISPATCHING"
                    && matches!(outcome, Err(_) | Ok(Some(Recovery::Unconfirmed)))
                {
                    let decision = record_failure(
                        &mut outbox,
                        &key,
                        4.0,
                        Failure::Ambiguous,
                        Backoff::default(),
                        0.5,
                    );
                    assert_eq!(decision, Some(Decision::AwaitEvidence));
                }
                assert_eq!((outbox, jobs), before, "{name} / {state}");
                continue;
            }

            // Even a fresh rejection confirms registration, never a proof verdict.
            let job = &jobs["jobs"][GAP];
            assert_eq!(job["state"], "submitted");
            assert_eq!(job["submission_id"], "new");
            assert_eq!(job["failures"], 0);
            let entry = &outbox["entries"][&key];
            assert_eq!(entry["state"], "RECONCILED");
            assert_eq!(entry["remote_ref"], "new");
            assert_eq!(entry["attempts"], 1);
            assert_eq!(entry["history"][0]["state"], "REMOTE_ACCEPTED");
            assert_eq!(entry["history"][1]["state"], "RECONCILED");
            assert_eq!(
                outbox["stats"],
                json!({"reconciled": 4, "reconciled_from_recovery": 2})
            );
            let saved = (outbox.clone(), jobs.clone());
            assert_eq!(
                observe(&mut outbox, &mut jobs, 4.0),
                Ok(Some(Recovery::AlreadyRecorded))
            );
            assert_eq!((outbox, jobs), saved);
        }
    }
}

fn marker(id: &str) -> Value {
    json!({"uploaded": true, "head": HEAD, "submission_id": id})
}

fn remote(state: &str, id: &str) -> Value {
    json!({
        "gap": GAP, "kind": "prove", "handle": "team", "state": state, "submission_id": id,
        "diagnostic": "synthetic-extra", "requested": marker(id)
    })
}

#[test]
fn gateway_status_evidence() {
    let cli = Fixture::new();
    let fresh = marker("new");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for state in [
                "submitted",
                "checking",
                "kernel_verified",
                "accepted",
                "rejected",
            ] {
                cli.check(
                    state,
                    remote(state, "new"),
                    &fresh,
                    Ok(Some(Recovery::Recorded)),
                );
            }
        });
        scope.spawn(|| {
            for field in ["gap", "handle", "kind"] {
                let mut wrong = remote("accepted", "new");
                wrong[field] = json!("different");
                cli.check(field, wrong, &fresh, Ok(None));
            }
            // Local and remote IDs agree, but belong to the previous upload.
            cli.check(
                "prior",
                remote("rejected", "old"),
                &marker("old"),
                Ok(Some(Recovery::Unconfirmed)),
            );
            for state in ["working", "unknown", "proved", "open"] {
                let mut reply = remote(state, "new");
                reply["status"] = json!(state);
                cli.check(state, reply, &fresh, Ok(Some(Recovery::Unconfirmed)));
            }
            // A fresh local marker cannot replace an ambiguous remote ID.
            for (name, id) in [
                ("absent-id", None),
                ("null-id", Some(Value::Null)),
                ("empty-id", Some(json!(""))),
                ("different-id", Some(json!("other"))),
            ] {
                let mut reply = remote("accepted", "new");
                if let Some(id) = id {
                    reply["submission_id"] = id;
                } else {
                    reply.as_object_mut().unwrap().remove("submission_id");
                }
                cli.check(name, reply, &fresh, Ok(Some(Recovery::Unconfirmed)));
            }
            // A marker embedded in the CLI output cannot replace local evidence.
            for (name, local) in [
                ("missing", json!({})),
                ("stale-id", marker("old")),
                (
                    "not-uploaded",
                    json!({"uploaded": false, "head": HEAD, "submission_id": "new"}),
                ),
                (
                    "stale-head",
                    json!({"uploaded": true, "head": "c".repeat(40), "submission_id": "new"}),
                ),
            ] {
                cli.check(
                    name,
                    remote("checking", "new"),
                    &local,
                    Ok(Some(Recovery::Unconfirmed)),
                );
            }
        });
        scope.spawn(|| {
            cli.check(
                "truncated",
                r#"{"gap":"L-demo""#,
                &fresh,
                Err(StatusError::InvalidJson),
            );
            let mut malformed = remote("submitted", "new");
            malformed["submission_id"] = json!(42);
            cli.check(
                "bad-shape",
                malformed,
                &fresh,
                Err(StatusError::InvalidStatus),
            );
            // Both commands print complete matching JSON before failing to complete successfully.
            cli.check(
                "refused",
                remote("accepted", "new"),
                &fresh,
                Err(StatusError::UnsuccessfulExit),
            );
            cli.check(
                "timeout",
                remote("accepted", "new"),
                &fresh,
                Err(StatusError::TimedOut),
            );
        });
    });
}
