mod wakeup_tests {
    use super::super::wait_for_queue_wakeup;
    use std::time::Duration;
    use tokio::sync::broadcast;

    #[tokio::test]
    async fn closed_queue_receiver_uses_bounded_poll_delay() {
        let (tx, rx) = broadcast::channel(1);
        let mut wakeup = Some(rx);
        drop(tx);
        let delay = Duration::from_millis(15);
        let start = tokio::time::Instant::now();
        wait_for_queue_wakeup(&mut wakeup, delay).await;
        assert!(wakeup.is_none());
        assert!(start.elapsed() >= delay);
    }

    #[tokio::test]
    async fn silent_listener_during_reconnect_allows_timed_claims_and_later_wakes() {
        let (tx, rx) = broadcast::channel(1);
        let mut wakeup = Some(rx);
        let delay = Duration::from_millis(15);
        let start = tokio::time::Instant::now();
        wait_for_queue_wakeup(&mut wakeup, delay).await;
        assert!(start.elapsed() >= delay);
        tx.send(()).unwrap();
        wait_for_queue_wakeup(&mut wakeup, Duration::from_secs(1)).await;
        assert!(matches!(
            wakeup.as_mut().unwrap().try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn lagged_receiver_coalesces_the_backlog_but_keeps_new_events() {
        let (tx, rx) = broadcast::channel(1);
        let mut wakeup = Some(rx);
        tx.send(()).unwrap();
        tx.send(()).unwrap();
        wait_for_queue_wakeup(&mut wakeup, Duration::from_secs(1)).await;
        assert!(matches!(
            wakeup.as_mut().unwrap().try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        tx.send(()).unwrap();
        assert!(wakeup.as_mut().unwrap().try_recv().is_ok());
    }
}

mod certificate_completion_tests {
    use super::super::*;
    use pm_domain::CertificateJobOutcome::{Failed, Ready};

    const SOURCE_SHA256: &str = "e8f9967f4cb7b1b19f35312aeec5923cd37b6250af5fc148a2e110ddc3314be3";
    const KPROOF_SHA256: &str = "ce9fcb3142ecb21459686b73065c2e80bd63c0c892bcbf2df2212874ab709ced";

    fn worker_result() -> Value {
        json!({
            "source_sha256": SOURCE_SHA256,
            "kproof_sha256": KPROOF_SHA256,
            "kproof": "S1BSRgEA/4B0ZXN0",
            "dependencies": [{"module": "Demo.Dependency", "sha256": "a".repeat(64)}],
        })
    }

    #[test]
    fn certificate_completion_recovers_exact_bytes_and_accepts_existing_error_forms() {
        let result = worker_result();
        for payload in [
            json!({"result": result}),
            json!({
                "ok": true,
                "artifact_sha256": KPROOF_SHA256,
                "dependency_json": result["dependencies"].to_string(),
                "dependencies": result["dependencies"],
                "result": result,
            }),
        ] {
            let outcome = certificate_outcome(payload.as_object().unwrap()).unwrap();
            let Ready(artifact) = outcome else {
                panic!("successful worker result did not yield an artifact");
            };
            assert_eq!(artifact.bytes, b"KPRF\x01\x00\xff\x80test");
            assert_eq!(artifact.sha256, KPROOF_SHA256);
            assert_eq!(artifact.source_sha256, SOURCE_SHA256);
            assert_eq!(artifact.dependencies[0].module, "Demo.Dependency");
        }

        for payload in [
            json!({"error": "compiler failed"}),
            json!({"ok": false, "diagnostic": "compiler failed"}),
        ] {
            assert_eq!(
                certificate_outcome(payload.as_object().unwrap()).unwrap(),
                Failed(Some("compiler failed".into()))
            );
        }
    }

    #[test]
    fn incomplete_or_inconsistent_certificate_completion_is_rejected() {
        for payload in [
            json!({"ok": true, "artifact_sha256": KPROOF_SHA256}),
            json!({"result": null}),
            json!({"result": "missing artifact"}),
            json!({"ok": false, "result": worker_result()}),
            json!({"error": "failure", "result": worker_result()}),
            json!({"ok": true, "error": "failure"}),
            json!({"result": worker_result(), "artifact_sha256": SOURCE_SHA256}),
            json!({"result": worker_result(), "dependency_json": "[]"}),
        ] {
            assert!(certificate_outcome(payload.as_object().unwrap()).is_err());
        }
        for (key, value) in [
            ("kproof", json!("not base64")),
            ("kproof", json!("S1BSRgE=")),
            ("kproof", json!("Ynl0ZXM=")),
            ("kproof_sha256", json!(SOURCE_SHA256)),
            ("source_sha256", json!("not a digest")),
            (
                "dependencies",
                json!([{"module": " Demo.Dep", "sha256": "a".repeat(64)}]),
            ),
            (
                "dependencies",
                json!([{"module": "Demo.Dep", "sha256": "bad digest"}]),
            ),
            (
                "dependencies",
                json!([
                    {"module": "Demo.Dep", "sha256": "a".repeat(64)},
                    {"module": "Demo.Dep", "sha256": "b".repeat(64)},
                ]),
            ),
        ] {
            let mut result = worker_result();
            result[key] = value;
            let payload = json!({"result": result});
            assert!(
                certificate_outcome(payload.as_object().unwrap()).is_err(),
                "{key}"
            );
        }
    }
}
