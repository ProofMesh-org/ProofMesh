use super::*;
use pm_domain::{
    MultiMergeExportFrame, MultiMergeExportHeader, MultiMergeExportNode, MultiMergeReceiptPayload,
};
use pm_service::verifier::assembly::multi_file::MultiFileManifestSummary;
use std::collections::BTreeMap;
use std::fs;
use std::sync::Mutex;
use std::time::Duration;

struct FakeHost {
    pending: Mutex<Vec<MultiMergePendingTask>>,
    exports: Mutex<BTreeMap<(String, i32), Result<String, HostError>>>,
    downloads: Mutex<Vec<(String, i32)>>,
    settled: Mutex<Vec<(String, i32, String)>>,
}

impl MultiMergeHostApi for FakeHost {
    fn list_pending_tasks(&self) -> Result<Vec<MultiMergePendingTask>, HostError> {
        Ok(self.pending.lock().unwrap().clone())
    }
    fn download_export_ndjson(
        &self,
        task_id: &str,
        merge_version: Option<i32>,
        dest_path: &Path,
    ) -> Result<u64, HostError> {
        let v = merge_version.unwrap_or(1);
        self.downloads.lock().unwrap().push((task_id.to_owned(), v));
        let res = self
            .exports
            .lock()
            .unwrap()
            .get(&(task_id.to_owned(), v))
            .cloned()
            .unwrap_or_else(|| Err(HostError::new(HostErrorKind::Transient, "missing fixture")));
        let content = res?;
        fs::write(dest_path, &content)
            .map_err(|e| HostError::new(HostErrorKind::Transient, e.to_string()))?;
        Ok(content.len() as u64)
    }
    fn settle_task(
        &self,
        task_id: &str,
        signed: &SignedMultiMergeReceipt,
    ) -> Result<MultiMergeSettleResponse, HostError> {
        let payload: MultiMergeReceiptPayload = serde_json::from_str(&signed.payload).unwrap();
        self.settled.lock().unwrap().push((
            task_id.to_owned(),
            payload.merge_version,
            payload.outcome.clone(),
        ));
        Ok(MultiMergeSettleResponse {
            ok: true,
            applied: true,
            task_id: task_id.to_owned(),
            merge_version: payload.merge_version,
            status: "PREFLIGHT_PASSED".into(),
            manifest_sha256: payload.manifest_sha256,
        })
    }
}

struct PassThroughVerifier;

impl ProjectVerifier for PassThroughVerifier {
    fn verify_project(
        &self,
        project_dir: &Path,
        _build_dir: &Path,
    ) -> Result<VerifyOutcome, String> {
        let manifest: MultiFileManifestSummary =
            serde_json::from_slice(&fs::read(project_dir.join("manifest.json")).unwrap()).unwrap();
        Ok(VerifyOutcome {
            receipt_payload: MultiMergeReceiptPayload {
                schema_version: 1,
                task_id: manifest.task_id,
                merge_version: manifest.merge_version,
                module_name: manifest.module_name,
                frozen_statement_sha256: manifest.frozen_statement_sha256,
                manifest_sha256: manifest.manifest_sha256,
                node_count: manifest.node_count,
                total_source_bytes: manifest.total_source_bytes,
                outcome: "passed".into(),
                failure_class: None,
                axioms: vec!["propext".into()],
                toolchain: "leanprover/lean4:v4.36.0".into(),
                baseline_manifest_sha256: "0".repeat(64),
                worker_id: "test-worker".into(),
                elapsed_ms: 42,
                detail: None,
                artifact_uri: None,
            },
            modules_compiled: 3,
            modules_cached: 0,
            modules_total: 3,
        })
    }
}

fn ndjson_for(task_id: &str, merge_version: i32, helpers: &str) -> String {
    let header = MultiMergeExportFrame::Header(MultiMergeExportHeader {
        format_version: 1,
        task_id: task_id.into(),
        merge_version,
        module_name: "Demo.Task".into(),
        frozen_statement: "theorem demo_root : True".into(),
        imports: vec!["Init".into()],
        allowed_imports: vec!["Init".into()],
        shared_prelude: String::new(),
    });
    let node = MultiMergeExportFrame::Node(MultiMergeExportNode {
        id: "root".into(),
        seq: 1,
        root: true,
        statement: "theorem demo_root : True".into(),
        imports: vec!["Init".into()],
        deps: vec![],
        children: vec![],
        body: Some("by trivial".into()),
        helpers: helpers.into(),
        decomposed: false,
    });
    format!(
        "{}\n{}\n",
        serde_json::to_string(&header).unwrap(),
        serde_json::to_string(&node).unwrap()
    )
}

fn pending_task(task_id: &str, merge_version: i32) -> MultiMergePendingTask {
    MultiMergePendingTask {
        task_id: task_id.into(),
        module_name: "Demo.Task".into(),
        merge_version,
        status: "ACTIVE".into(),
        node_count: 1,
        estimated_bytes: 256,
    }
}

#[test]
fn first_task_assembly_failure_does_not_block_second_task_and_resets_on_replan() {
    let work = tempfile::tempdir().unwrap();
    let mut exports = BTreeMap::new();
    // Task 1 v1 has forbidden `run_tac` -> deterministic assembly/export failure.
    exports.insert(
        ("L-bad".into(), 1),
        Ok(ndjson_for("L-bad", 1, "run_tac pure ()")),
    );
    // Task 1 v2 (after replan) is fixed.
    exports.insert(
        ("L-bad".into(), 2),
        Ok(ndjson_for(
            "L-bad",
            2,
            "private lemma ok_h : True := trivial",
        )),
    );
    // Task 2 v1 is valid.
    exports.insert(("L-good".into(), 1), Ok(ndjson_for("L-good", 1, "")));

    let host = FakeHost {
        pending: Mutex::new(vec![pending_task("L-bad", 1), pending_task("L-good", 1)]),
        exports: Mutex::new(exports),
        downloads: Mutex::new(Vec::new()),
        settled: Mutex::new(Vec::new()),
    };
    let export_opts = ExportOptions {
        toolchain: "leanprover/lean4:v4.36.0".into(),
        mathlib_rev: None,
    };
    let cfg = CycleConfig {
        work_dir: work.path(),
        archive_dir: None,
        export_opts: &export_opts,
        receipt_key: "synthetic-test-receipt-key-0123456789abcdef",
    };
    let mut backoff = BackoffTracker::default();
    let t0 = Instant::now();

    // Cycle 1: L-bad fails assembly deterministically, L-good STILL settles in the same cycle!
    let r1 = run_cycle(&host, &PassThroughVerifier, &cfg, &mut backoff, &|| t0).unwrap();
    assert_eq!(r1.deterministic_errors, 1);
    assert_eq!(r1.settled, 1);
    assert_eq!(
        *host.settled.lock().unwrap(),
        vec![("L-good".into(), 1, "passed".into())]
    );
    assert!(backoff.last_error("L-bad").unwrap().contains("run_tac"));

    // Cycle 2 (+10s, inside cooldown): L-bad v1 is skipped without re-downloading.
    *host.pending.lock().unwrap() = vec![pending_task("L-bad", 1)];
    let downloads_before = host.downloads.lock().unwrap().len();
    let t2 = t0 + Duration::from_secs(10);
    let r2 = run_cycle(&host, &PassThroughVerifier, &cfg, &mut backoff, &|| t2).unwrap();
    assert_eq!(r2.skipped_backoff, 1);
    assert_eq!(host.downloads.lock().unwrap().len(), downloads_before);

    // Cycle 3 (+11s, after replan bumps L-bad to v2): cooldown resets immediately and settles!
    *host.pending.lock().unwrap() = vec![pending_task("L-bad", 2)];
    let t3 = t0 + Duration::from_secs(11);
    let r3 = run_cycle(&host, &PassThroughVerifier, &cfg, &mut backoff, &|| t3).unwrap();
    assert_eq!(r3.settled, 1);
    assert_eq!(r3.deterministic_errors, 0);
    assert_eq!(
        *host.settled.lock().unwrap(),
        vec![
            ("L-good".into(), 1, "passed".into()),
            ("L-bad".into(), 2, "passed".into()),
        ]
    );
}

#[test]
fn transient_download_and_stale_conflict_errors_rate_limit_and_continue_queue() {
    let work = tempfile::tempdir().unwrap();
    let mut exports = BTreeMap::new();
    exports.insert(
        ("L-stale".into(), 1),
        Err(HostError::new(
            HostErrorKind::Conflict,
            "409 stale merge_version",
        )),
    );
    exports.insert(
        ("L-net".into(), 1),
        Err(HostError::new(HostErrorKind::Transient, "502 bad gateway")),
    );
    exports.insert(("L-ok".into(), 1), Ok(ndjson_for("L-ok", 1, "")));

    let host = FakeHost {
        pending: Mutex::new(vec![
            pending_task("L-stale", 1),
            pending_task("L-net", 1),
            pending_task("L-ok", 1),
        ]),
        exports: Mutex::new(exports),
        downloads: Mutex::new(Vec::new()),
        settled: Mutex::new(Vec::new()),
    };
    let export_opts = ExportOptions {
        toolchain: "leanprover/lean4:v4.36.0".into(),
        mathlib_rev: None,
    };
    let cfg = CycleConfig {
        work_dir: work.path(),
        archive_dir: None,
        export_opts: &export_opts,
        receipt_key: "synthetic-test-receipt-key-0123456789abcdef",
    };
    let mut backoff = BackoffTracker::default();
    let t0 = Instant::now();

    let report = run_cycle(&host, &PassThroughVerifier, &cfg, &mut backoff, &|| t0).unwrap();
    assert_eq!(report.retryable_errors, 2);
    assert_eq!(report.settled, 1);
    assert_eq!(
        *host.settled.lock().unwrap(),
        vec![("L-ok".into(), 1, "passed".into())]
    );
}

#[test]
fn cooldown_uses_monotonic_clock_at_failure_time_not_cycle_start() {
    use std::sync::atomic::{AtomicU64, Ordering};

    struct SlowVerifier<'a> {
        elapsed_secs: &'a AtomicU64,
    }
    impl ProjectVerifier for SlowVerifier<'_> {
        fn verify_project(
            &self,
            project_dir: &Path,
            build_dir: &Path,
        ) -> Result<VerifyOutcome, String> {
            // Simulate a 120s compile on the first task before the second task fails.
            self.elapsed_secs.fetch_add(120, Ordering::SeqCst);
            PassThroughVerifier.verify_project(project_dir, build_dir)
        }
    }

    let work = tempfile::tempdir().unwrap();
    let mut exports = BTreeMap::new();
    exports.insert(("L-slow".into(), 1), Ok(ndjson_for("L-slow", 1, "")));
    exports.insert(
        ("L-fail-after".into(), 1),
        Err(HostError::new(HostErrorKind::Transient, "503 unavailable")),
    );
    let host = FakeHost {
        pending: Mutex::new(vec![
            pending_task("L-slow", 1),
            pending_task("L-fail-after", 1),
        ]),
        exports: Mutex::new(exports),
        downloads: Mutex::new(Vec::new()),
        settled: Mutex::new(Vec::new()),
    };
    let export_opts = ExportOptions {
        toolchain: "leanprover/lean4:v4.36.0".into(),
        mathlib_rev: None,
    };
    let cfg = CycleConfig {
        work_dir: work.path(),
        archive_dir: None,
        export_opts: &export_opts,
        receipt_key: "synthetic-test-receipt-key-0123456789abcdef",
    };
    let mut backoff = BackoffTracker::default();
    let base = Instant::now();
    let elapsed_secs = AtomicU64::new(0);
    let now_fn = || base + Duration::from_secs(elapsed_secs.load(Ordering::SeqCst));

    let r1 = run_cycle(
        &host,
        &SlowVerifier {
            elapsed_secs: &elapsed_secs,
        },
        &cfg,
        &mut backoff,
        &now_fn,
    )
    .unwrap();
    assert_eq!(r1.settled, 1);
    assert_eq!(r1.retryable_errors, 1);

    // At t0 + 140s (20s after L-fail-after failed at t0 + 120s), its 30s
    // cooldown MUST still have ~10s remaining (would have expired at t0+30s
    // if computed from cycle start t0!).
    let rem = backoff
        .cooldown_remaining("L-fail-after", 1, base + Duration::from_secs(140))
        .expect("cooldown must be measured from failure time t0+120s");
    assert_eq!(rem.0.as_secs(), 10);
}
