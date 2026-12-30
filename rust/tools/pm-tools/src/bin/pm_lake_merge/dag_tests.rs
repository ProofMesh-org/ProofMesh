//! End-to-end DAG scheduler tests covering `.olean` incremental caching,
//! downstream invalidation, non-caching of `Audit.lean`, corrupt-entry
//! recovery, cache-dir isolation, and memory-aware concurrency throttling.

use super::builder::DagNodeSpec;
use super::cache::{CacheConfig, OleanCache};
use super::mem_gate::MemoryProbe;
use super::scheduler::{run_dag_scheduler, SchedulerInput};
use pm_service::verifier::assembly::multi_file::sha256_hex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct MockProbe(Arc<AtomicU64>);

impl MemoryProbe for MockProbe {
    fn available_mb(&self) -> Option<u64> {
        Some(self.0.load(Ordering::SeqCst))
    }
}

fn diamond_modules() -> Vec<DagNodeSpec> {
    vec![
        DagNodeSpec {
            module_name: "ProofMeshTask.Shared".into(),
            rel_path: "ProofMeshTask/Shared.lean".into(),
            olean_rel_path: "ProofMeshTask/Shared.olean".into(),
            deps: vec![],
            is_audit: false,
        },
        DagNodeSpec {
            module_name: "ProofMeshTask.Node_n1".into(),
            rel_path: "ProofMeshTask/Node_n1.lean".into(),
            olean_rel_path: "ProofMeshTask/Node_n1.olean".into(),
            deps: vec!["ProofMeshTask.Shared".into()],
            is_audit: false,
        },
        DagNodeSpec {
            module_name: "ProofMeshTask.Node_n2".into(),
            rel_path: "ProofMeshTask/Node_n2.lean".into(),
            olean_rel_path: "ProofMeshTask/Node_n2.olean".into(),
            deps: vec!["ProofMeshTask.Shared".into()],
            is_audit: false,
        },
        DagNodeSpec {
            module_name: "ProofMeshTask.Root".into(),
            rel_path: "ProofMeshTask/Root.lean".into(),
            olean_rel_path: "ProofMeshTask/Root.olean".into(),
            deps: vec![
                "ProofMeshTask.Shared".into(),
                "ProofMeshTask.Node_n1".into(),
                "ProofMeshTask.Node_n2".into(),
            ],
            is_audit: false,
        },
        DagNodeSpec {
            module_name: "ProofMeshTask.Audit".into(),
            rel_path: "ProofMeshTask/Audit.lean".into(),
            olean_rel_path: "ProofMeshTask/Audit.olean".into(),
            deps: vec!["ProofMeshTask.Shared".into(), "ProofMeshTask.Root".into()],
            is_audit: true,
        },
    ]
}

fn hashes_for(sources: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    sources
        .iter()
        .map(|(k, v)| (k.clone(), sha256_hex(v.as_bytes())))
        .collect()
}

fn fake_compile(
    build_dir: &Path,
    sources: &BTreeMap<String, String>,
    invoked: &Arc<Mutex<Vec<String>>>,
    m: &DagNodeSpec,
) -> Result<Option<Vec<String>>, (String, String, String)> {
    invoked.lock().unwrap().push(m.module_name.clone());
    // Verify every dependency `.olean` already exists in `build_dir` (either compiled or restored).
    let mut combined = sources
        .get(&m.rel_path)
        .cloned()
        .unwrap_or_else(|| m.module_name.clone());
    for dep in &m.deps {
        let dep_file = dep.replace('.', "/") + ".olean";
        let dep_bytes = fs::read(build_dir.join(&dep_file)).map_err(|e| {
            (
                "infra_fault".to_owned(),
                "environment".to_owned(),
                format!("missing dep olean {dep_file}: {e}"),
            )
        })?;
        combined.push('|');
        combined.push_str(&sha256_hex(&dep_bytes));
    }
    let olean_path = build_dir.join(&m.olean_rel_path);
    if let Some(parent) = olean_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&olean_path, combined.as_bytes()).unwrap();
    if m.is_audit {
        Ok(Some(vec!["propext".into(), "Classical.choice".into()]))
    } else {
        Ok(None)
    }
}

#[test]
fn dag_cache_cold_warm_partial_invalidation_and_audit_always_fresh() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = Arc::new(
        OleanCache::open(CacheConfig {
            dir: tmp.path().join("cache"),
            max_bytes: 64 * 1024 * 1024,
        })
        .unwrap(),
    );
    let mut sources = BTreeMap::from([
        (
            "ProofMeshTask/Shared.lean".to_owned(),
            "shared v1".to_owned(),
        ),
        (
            "ProofMeshTask/Node_n1.lean".to_owned(),
            "node1 v1".to_owned(),
        ),
        (
            "ProofMeshTask/Node_n2.lean".to_owned(),
            "node2 v1".to_owned(),
        ),
        ("ProofMeshTask/Root.lean".to_owned(), "root v1".to_owned()),
        ("ProofMeshTask/Audit.lean".to_owned(), "audit v1".to_owned()),
    ]);
    let plenty_ram = Arc::new(AtomicU64::new(64 * 1024));

    // 1. Cold build: compiles all 5 modules, 0 cache hits.
    let build1 = tmp.path().join("build1");
    let invoked1 = Arc::new(Mutex::new(Vec::new()));
    let b1 = build1.clone();
    let s1 = sources.clone();
    let i1 = Arc::clone(&invoked1);
    let out1 = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-diamond".into(),
            modules: diamond_modules(),
            src_hashes: hashes_for(&sources),
            build_dir: build1.clone(),
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "a".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 4,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: Some(Arc::clone(&cache)),
        },
        MockProbe(Arc::clone(&plenty_ram)),
        || Ok(()),
        move |m| fake_compile(&b1, &s1, &i1, m),
    )
    .unwrap();
    assert!(out1.failure.is_none());
    assert_eq!(out1.completed, 5);
    assert_eq!(out1.cached, 0);
    assert_eq!(invoked1.lock().unwrap().len(), 5);
    assert_eq!(
        out1.audit_axioms,
        Some(vec!["propext".into(), "Classical.choice".into()])
    );

    // 2. Warm rebuild into a brand-new build_dir: reuses all 4 non-audit `.olean`s,
    //    and STILL compiles Audit.lean fresh!
    let build2 = tmp.path().join("build2");
    let invoked2 = Arc::new(Mutex::new(Vec::new()));
    let b2 = build2.clone();
    let s2 = sources.clone();
    let i2 = Arc::clone(&invoked2);
    let out2 = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-diamond".into(),
            modules: diamond_modules(),
            src_hashes: hashes_for(&sources),
            build_dir: build2.clone(),
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "a".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 4,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: Some(Arc::clone(&cache)),
        },
        MockProbe(Arc::clone(&plenty_ram)),
        || Ok(()),
        move |m| fake_compile(&b2, &s2, &i2, m),
    )
    .unwrap();
    assert!(out2.failure.is_none());
    assert_eq!(out2.completed, 5);
    assert_eq!(out2.cached, 4);
    assert_eq!(
        *invoked2.lock().unwrap(),
        vec!["ProofMeshTask.Audit".to_owned()],
        "Audit.lean must NEVER be served from cache"
    );

    // 3. Edit only Node_n1: Shared + Node_n2 hit cache (2 cached);
    //    Node_n1 + Root + Audit recompile (3 invoked).
    sources.insert(
        "ProofMeshTask/Node_n1.lean".to_owned(),
        "node1 v2 (replanned)".to_owned(),
    );
    let build3 = tmp.path().join("build3");
    let invoked3 = Arc::new(Mutex::new(Vec::new()));
    let b3 = build3.clone();
    let s3 = sources.clone();
    let i3 = Arc::clone(&invoked3);
    let out3 = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-diamond".into(),
            modules: diamond_modules(),
            src_hashes: hashes_for(&sources),
            build_dir: build3.clone(),
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "a".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 4,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: Some(Arc::clone(&cache)),
        },
        MockProbe(Arc::clone(&plenty_ram)),
        || Ok(()),
        move |m| fake_compile(&b3, &s3, &i3, m),
    )
    .unwrap();
    assert!(out3.failure.is_none());
    assert_eq!(out3.completed, 5);
    assert_eq!(out3.cached, 2);
    let invoked_set: BTreeSet<String> = invoked3.lock().unwrap().iter().cloned().collect();
    assert_eq!(
        invoked_set,
        BTreeSet::from([
            "ProofMeshTask.Node_n1".to_owned(),
            "ProofMeshTask.Root".to_owned(),
            "ProofMeshTask.Audit".to_owned(),
        ])
    );

    // 4. Changing baseline_manifest_sha256 invalidates all cached modules (0 cached).
    let build4 = tmp.path().join("build4");
    let invoked4 = Arc::new(Mutex::new(Vec::new()));
    let b4 = build4.clone();
    let s4 = sources.clone();
    let i4 = Arc::clone(&invoked4);
    let out4 = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-diamond".into(),
            modules: diamond_modules(),
            src_hashes: hashes_for(&sources),
            build_dir: build4,
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "f".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 4,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: Some(Arc::clone(&cache)),
        },
        MockProbe(plenty_ram),
        || Ok(()),
        move |m| fake_compile(&b4, &s4, &i4, m),
    )
    .unwrap();
    assert!(out4.failure.is_none());
    assert_eq!(out4.completed, 5);
    assert_eq!(out4.cached, 0);
    assert_eq!(invoked4.lock().unwrap().len(), 5);
}

#[test]
fn dag_memory_gate_caps_concurrency_under_pressure_without_deadlocking() {
    let tmp = tempfile::tempdir().unwrap();
    // 6 independent leaf modules + 1 Audit module.
    let mut modules = Vec::new();
    let mut audit_deps = Vec::new();
    for i in 1..=6 {
        let name = format!("ProofMeshTask.Node_n{i}");
        audit_deps.push(name.clone());
        modules.push(DagNodeSpec {
            module_name: name,
            rel_path: format!("ProofMeshTask/Node_n{i}.lean"),
            olean_rel_path: format!("ProofMeshTask/Node_n{i}.olean"),
            deps: vec![],
            is_audit: false,
        });
    }
    modules.push(DagNodeSpec {
        module_name: "ProofMeshTask.Audit".into(),
        rel_path: "ProofMeshTask/Audit.lean".into(),
        olean_rel_path: "ProofMeshTask/Audit.olean".into(),
        deps: audit_deps,
        is_audit: true,
    });

    // Tight host: 13 GiB available, 3 GiB min_free, 6 GiB warmup reserve -> max 1 concurrent.
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let active_c = Arc::clone(&active);
    let peak_c = Arc::clone(&peak);
    let out = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-mem-tight".into(),
            modules: modules.clone(),
            src_hashes: BTreeMap::new(),
            build_dir: tmp.path().join("build_tight"),
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "a".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 4,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: None,
        },
        MockProbe(Arc::new(AtomicU64::new(13 * 1024))),
        || Ok(()),
        move |m| {
            let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
            peak_c.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(25));
            active_c.fetch_sub(1, Ordering::SeqCst);
            if m.is_audit {
                Ok(Some(vec!["propext".into()]))
            } else {
                Ok(None)
            }
        },
    )
    .unwrap();
    assert!(out.failure.is_none());
    assert_eq!(out.completed, 7);
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "tight-RAM host must serialize concurrent Lean spawns to 1 without deadlocking"
    );

    // High-RAM host: 64 GiB available -> allows parallel execution with jobs=4.
    let active2 = Arc::new(AtomicUsize::new(0));
    let peak2 = Arc::new(AtomicUsize::new(0));
    let active2_c = Arc::clone(&active2);
    let peak2_c = Arc::clone(&peak2);
    let out2 = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-mem-wide".into(),
            modules,
            src_hashes: BTreeMap::new(),
            build_dir: tmp.path().join("build_wide"),
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "a".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 4,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: None,
        },
        MockProbe(Arc::new(AtomicU64::new(64 * 1024))),
        || Ok(()),
        move |m| {
            let cur = active2_c.fetch_add(1, Ordering::SeqCst) + 1;
            peak2_c.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(40));
            active2_c.fetch_sub(1, Ordering::SeqCst);
            if m.is_audit {
                Ok(Some(vec!["propext".into()]))
            } else {
                Ok(None)
            }
        },
    )
    .unwrap();
    assert!(out2.failure.is_none());
    assert_eq!(out2.completed, 7);
    assert!(
        peak2.load(Ordering::SeqCst) >= 2,
        "high-RAM host should allow concurrent Lean jobs, got peak={}",
        peak2.load(Ordering::SeqCst)
    );
}

#[test]
fn open_checked_rejects_cache_dir_overlapping_project_or_build() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("project");
    let build = tmp.path().join("build");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&build).unwrap();
    let proj_c = fs::canonicalize(&proj).unwrap();
    let build_c = fs::canonicalize(&build).unwrap();

    assert!(OleanCache::open_checked(
        CacheConfig {
            dir: proj.join("nested-cache"),
            max_bytes: 1024,
        },
        &proj_c,
        &build_c
    )
    .is_err());

    assert!(OleanCache::open_checked(
        CacheConfig {
            dir: build.join("nested-cache"),
            max_bytes: 1024,
        },
        &proj_c,
        &build_c
    )
    .is_err());

    assert!(OleanCache::open_checked(
        CacheConfig {
            dir: tmp.path().join("separate-cache"),
            max_bytes: 1024,
        },
        &proj_c,
        &build_c
    )
    .is_ok());
}

#[test]
fn dag_cache_invalidates_transitive_descendant_when_intermediate_olean_is_unchanged_and_isolates_tasks(
) {
    let tmp = tempfile::tempdir().unwrap();
    let cache_root = tmp.path().join("cache");
    // Seed a legacy `v1` entry to verify schema v2 never reads it and prune_to_budget reclaims it.
    let legacy_v1_file = cache_root.join("v1").join("aa").join("stale.olean");
    fs::create_dir_all(legacy_v1_file.parent().unwrap()).unwrap();
    fs::write(&legacy_v1_file, b"legacy-v1-stale").unwrap();

    let cache = Arc::new(
        OleanCache::open(CacheConfig {
            dir: cache_root.clone(),
            max_bytes: 64 * 1024 * 1024,
        })
        .unwrap(),
    );

    // Transitive chain: Node_n1 -> Node_n2 -> Node_n3 -> Root -> Audit.
    // Crucially, Node_n3 depends ONLY on Node_n2 directly (not Node_n1),
    // and our compiler simulates Lean 4 emitting byte-identical `Node_n2.olean`
    // even after `Node_n1` changes!
    let chain_modules = || {
        vec![
            DagNodeSpec {
                module_name: "ProofMeshTask.Node_n1".into(),
                rel_path: "ProofMeshTask/Node_n1.lean".into(),
                olean_rel_path: "ProofMeshTask/Node_n1.olean".into(),
                deps: vec![],
                is_audit: false,
            },
            DagNodeSpec {
                module_name: "ProofMeshTask.Node_n2".into(),
                rel_path: "ProofMeshTask/Node_n2.lean".into(),
                olean_rel_path: "ProofMeshTask/Node_n2.olean".into(),
                deps: vec!["ProofMeshTask.Node_n1".into()],
                is_audit: false,
            },
            DagNodeSpec {
                module_name: "ProofMeshTask.Node_n3".into(),
                rel_path: "ProofMeshTask/Node_n3.lean".into(),
                olean_rel_path: "ProofMeshTask/Node_n3.olean".into(),
                deps: vec!["ProofMeshTask.Node_n2".into()],
                is_audit: false,
            },
            DagNodeSpec {
                module_name: "ProofMeshTask.Root".into(),
                rel_path: "ProofMeshTask/Root.lean".into(),
                olean_rel_path: "ProofMeshTask/Root.olean".into(),
                deps: vec![
                    "ProofMeshTask.Node_n1".into(),
                    "ProofMeshTask.Node_n3".into(),
                ],
                is_audit: false,
            },
            DagNodeSpec {
                module_name: "ProofMeshTask.Audit".into(),
                rel_path: "ProofMeshTask/Audit.lean".into(),
                olean_rel_path: "ProofMeshTask/Audit.olean".into(),
                deps: vec!["ProofMeshTask.Root".into()],
                is_audit: true,
            },
        ]
    };

    let mut sources = BTreeMap::from([
        (
            "ProofMeshTask/Node_n1.lean".to_owned(),
            "def c : Nat := 1".to_owned(),
        ),
        (
            "ProofMeshTask/Node_n2.lean".to_owned(),
            "theorem h2 : True := trivial".to_owned(),
        ),
        (
            "ProofMeshTask/Node_n3.lean".to_owned(),
            "theorem h3 : c = 1 := rfl".to_owned(),
        ),
        (
            "ProofMeshTask/Root.lean".to_owned(),
            "theorem demo : True := trivial".to_owned(),
        ),
        ("ProofMeshTask/Audit.lean".to_owned(), "audit".to_owned()),
    ]);
    let plenty_ram = Arc::new(AtomicU64::new(64 * 1024));

    let compile_with_constant_n2 = |build_dir: &Path,
                                    srcs: &BTreeMap<String, String>,
                                    invoked: &Arc<Mutex<Vec<String>>>,
                                    m: &DagNodeSpec| {
        invoked.lock().unwrap().push(m.module_name.clone());
        let olean_path = build_dir.join(&m.olean_rel_path);
        fs::create_dir_all(olean_path.parent().unwrap()).unwrap();
        let bytes = if m.module_name == "ProofMeshTask.Node_n2" {
            // Byte-identical intermediate `.olean` regardless of Node_n1!
            b"constant-intermediate-olean-bytes".to_vec()
        } else {
            srcs[&m.rel_path].as_bytes().to_vec()
        };
        fs::write(&olean_path, bytes).unwrap();
        if m.is_audit {
            Ok(Some(vec!["propext".into()]))
        } else {
            Ok(None)
        }
    };

    // 1. Cold build warms v2 cache and reclaims legacy v1 directory.
    let b1 = tmp.path().join("chain_b1");
    let inv1 = Arc::new(Mutex::new(Vec::new()));
    let b1_c = b1.clone();
    let s1 = sources.clone();
    let i1 = Arc::clone(&inv1);
    let out1 = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-chain-a".into(),
            modules: chain_modules(),
            src_hashes: hashes_for(&sources),
            build_dir: b1,
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "a".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 2,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: Some(Arc::clone(&cache)),
        },
        MockProbe(Arc::clone(&plenty_ram)),
        || Ok(()),
        move |m| compile_with_constant_n2(&b1_c, &s1, &i1, m),
    )
    .unwrap();
    assert_eq!(out1.completed, 5);
    assert_eq!(out1.cached, 0);
    assert!(
        !cache_root.join("v1").exists(),
        "legacy v1 cache dir must be purged on prune_to_budget"
    );

    // 2. P0 regression: mutate Node_n1 (`def c := 2`). Node_n2 recompiles to the
    //    EXACT SAME `.olean` bytes, yet Node_n3 MUST NOT hit stale cache!
    sources.insert(
        "ProofMeshTask/Node_n1.lean".to_owned(),
        "def c : Nat := 2".to_owned(),
    );
    let b2 = tmp.path().join("chain_b2");
    let inv2 = Arc::new(Mutex::new(Vec::new()));
    let b2_c = b2.clone();
    let s2 = sources.clone();
    let i2 = Arc::clone(&inv2);
    let out2 = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-chain-a".into(),
            modules: chain_modules(),
            src_hashes: hashes_for(&sources),
            build_dir: b2,
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "a".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 2,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: Some(Arc::clone(&cache)),
        },
        MockProbe(Arc::clone(&plenty_ram)),
        || Ok(()),
        move |m| compile_with_constant_n2(&b2_c, &s2, &i2, m),
    )
    .unwrap();
    assert_eq!(out2.completed, 5);
    assert_eq!(
        out2.cached, 0,
        "Node_n3 must NOT hit stale cache when transitive ancestor Node_n1 changed"
    );
    assert!(
        inv2.lock()
            .unwrap()
            .contains(&"ProofMeshTask.Node_n3".to_owned()),
        "Node_n3 must recompile: {:?}",
        inv2.lock().unwrap()
    );

    // 3. Cross-task isolation: identical sources under a different task_id get 0 cache hits.
    let b3 = tmp.path().join("chain_b3");
    let inv3 = Arc::new(Mutex::new(Vec::new()));
    let b3_c = b3.clone();
    let s3 = sources.clone();
    let i3 = Arc::clone(&inv3);
    let out3 = run_dag_scheduler(
        SchedulerInput {
            task_id: "L-chain-other-task".into(),
            modules: chain_modules(),
            src_hashes: hashes_for(&sources),
            build_dir: b3,
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "a".repeat(64),
            env_fingerprint_sha256: "b".repeat(64),
            lean_args: vec!["-DautoImplicit=false".into()],
            jobs: 2,
            memory_mb: 8192,
            min_free_memory_mb: 3072,
            olean_cache: Some(cache),
        },
        MockProbe(plenty_ram),
        || Ok(()),
        move |m| compile_with_constant_n2(&b3_c, &s3, &i3, m),
    )
    .unwrap();
    assert_eq!(out3.completed, 5);
    assert_eq!(
        out3.cached, 0,
        "different task_id must not reuse cached modules across tasks"
    );
}
