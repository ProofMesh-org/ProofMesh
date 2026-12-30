use super::*;
use std::time::Duration;

fn sample_key(src_hash: &str, deps: &[(String, String, String)]) -> String {
    OleanCache::compute_key(&CacheKeyInput {
        task_id: "L-sample-task",
        toolchain: "leanprover/lean4:v4.36.0",
        baseline_manifest_sha256: &"a".repeat(64),
        env_fingerprint_sha256: &"b".repeat(64),
        lean_args: &["-DautoImplicit=false"],
        module_name: "ProofMeshTask.Node_n1",
        rel_path: "ProofMeshTask/Node_n1.lean",
        source_sha256: src_hash,
        dep_states: deps,
    })
}

#[test]
fn key_is_order_independent_for_deps_and_invalidates_on_any_input_change() {
    let deps_a = vec![
        (
            "ProofMeshTask.Node_n2".into(),
            "2".repeat(64),
            "d".repeat(64),
        ),
        (
            "ProofMeshTask.Shared".into(),
            "1".repeat(64),
            "e".repeat(64),
        ),
    ];
    let deps_b = vec![
        (
            "ProofMeshTask.Shared".into(),
            "1".repeat(64),
            "e".repeat(64),
        ),
        (
            "ProofMeshTask.Node_n2".into(),
            "2".repeat(64),
            "d".repeat(64),
        ),
    ];
    let k1 = sample_key(&"c".repeat(64), &deps_a);
    let k2 = sample_key(&"c".repeat(64), &deps_b);
    assert_eq!(k1, k2);

    let k_src = sample_key(&"d".repeat(64), &deps_a);
    assert_ne!(k1, k_src);

    let deps_changed_olean = vec![
        (
            "ProofMeshTask.Shared".into(),
            "9".repeat(64),
            "e".repeat(64),
        ),
        (
            "ProofMeshTask.Node_n2".into(),
            "2".repeat(64),
            "d".repeat(64),
        ),
    ];
    assert_ne!(k1, sample_key(&"c".repeat(64), &deps_changed_olean));

    // Even when dep `.olean` bytes are unchanged, changing upstream Merkle state invalidates.
    let deps_changed_merkle = vec![
        (
            "ProofMeshTask.Shared".into(),
            "1".repeat(64),
            "f".repeat(64),
        ),
        (
            "ProofMeshTask.Node_n2".into(),
            "2".repeat(64),
            "d".repeat(64),
        ),
    ];
    assert_ne!(k1, sample_key(&"c".repeat(64), &deps_changed_merkle));

    // Different task_id or lean_args invalidates even with identical sources and deps.
    let k_other_task = OleanCache::compute_key(&CacheKeyInput {
        task_id: "L-other-task",
        toolchain: "leanprover/lean4:v4.36.0",
        baseline_manifest_sha256: &"a".repeat(64),
        env_fingerprint_sha256: &"b".repeat(64),
        lean_args: &["-DautoImplicit=false"],
        module_name: "ProofMeshTask.Node_n1",
        rel_path: "ProofMeshTask/Node_n1.lean",
        source_sha256: &"c".repeat(64),
        dep_states: &deps_a,
    });
    assert_ne!(k1, k_other_task);

    let k_other_args = OleanCache::compute_key(&CacheKeyInput {
        task_id: "L-sample-task",
        toolchain: "leanprover/lean4:v4.36.0",
        baseline_manifest_sha256: &"a".repeat(64),
        env_fingerprint_sha256: &"b".repeat(64),
        lean_args: &["-DautoImplicit=true"],
        module_name: "ProofMeshTask.Node_n1",
        rel_path: "ProofMeshTask/Node_n1.lean",
        source_sha256: &"c".repeat(64),
        dep_states: &deps_a,
    });
    assert_ne!(k1, k_other_args);
}

#[test]
fn store_restore_corrupt_recovery_and_lru_prune() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = OleanCache::open(CacheConfig {
        dir: tmp.path().join("cache"),
        max_bytes: 512,
    })
    .unwrap();

    let build = tmp.path().join("build");
    fs::create_dir_all(&build).unwrap();
    let built1 = build.join("m1.olean");
    fs::write(&built1, b"olean-payload-1").unwrap();

    let key1 = sample_key(&"1".repeat(64), &[]);
    let h1 = sha256_hex(b"olean-payload-1");
    assert!(cache
        .store(
            &key1,
            "ProofMeshTask.Node_n1",
            &built1,
            &sha256_hex(b"other")
        )
        .is_err());
    assert!(cache.restore(&key1, &build.join("unexpected")).is_none());
    cache
        .store(&key1, "ProofMeshTask.Node_n1", &built1, &h1)
        .unwrap();

    let restored1 = build.join("restored1.olean");
    assert_eq!(
        cache.restore(&key1, &restored1).as_deref(),
        Some(h1.as_str())
    );
    assert_eq!(fs::read(&restored1).unwrap(), b"olean-payload-1");

    // Corrupt cached olean -> restore must reject and clean up without panicking.
    let (cached_olean, _) = cache.entry_paths(&key1).unwrap();
    fs::write(&cached_olean, b"tampered-bytes!").unwrap();
    let restored_bad = build.join("restored_bad.olean");
    assert!(cache.restore(&key1, &restored_bad).is_none());
    assert!(!restored_bad.exists());
    assert!(!cached_olean.exists());

    // LRU pruning keeps newest entries within budget.
    let big = vec![b'x'; 260];
    let mut keys = Vec::new();
    for i in 0..3u8 {
        let k = sample_key(&format!("{i}").repeat(64), &[]);
        let p = build.join(format!("big_{i}.olean"));
        fs::write(&p, &big).unwrap();
        cache
            .store(&k, &format!("M{i}"), &p, &sha256_hex(&big))
            .unwrap();
        let (olean_path, meta_path) = cache.entry_paths(&k).unwrap();
        let past = SystemTime::now() - Duration::from_secs(60 * (3 - u64::from(i)));
        for p in [&meta_path, &olean_path] {
            let f = OpenOptions::new().write(true).open(p).unwrap();
            let _ = f.set_modified(past);
        }
        keys.push(k);
    }
    let evicted = cache.prune_to_budget();
    assert!(
        evicted >= 2,
        "expected at least 2 oldest entries evicted, got {evicted}"
    );
    assert!(cache.restore(&keys[0], &build.join("out0.olean")).is_none());
    assert!(cache.restore(&keys[2], &build.join("out2.olean")).is_some());
}

#[test]
fn prune_to_budget_cleans_orphan_oleans_and_accounts_for_their_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = OleanCache::open(CacheConfig {
        dir: tmp.path().join("cache"),
        max_bytes: 512,
    })
    .unwrap();

    // 1. Fresh orphan `.olean` (within 300s grace period) MUST NOT be deleted
    //    so concurrent `store()` writers are never clobbered mid-flight.
    let orphan_key = sample_key(&"7".repeat(64), &[]);
    let (orphan_olean, orphan_meta) = cache.entry_paths(&orphan_key).unwrap();
    fs::create_dir_all(orphan_olean.parent().unwrap()).unwrap();
    fs::write(&orphan_olean, vec![b'z'; 700]).unwrap();
    assert!(!orphan_meta.exists());

    assert_eq!(
        cache.prune_to_budget(),
        0,
        "fresh orphan .olean within grace period must be preserved"
    );
    assert!(orphan_olean.exists());

    // Age the orphan past the 300s grace window -> now evicted cleanly.
    let stale_mtime = SystemTime::now() - Duration::from_secs(600);
    let _ = OpenOptions::new()
        .write(true)
        .open(&orphan_olean)
        .unwrap()
        .set_modified(stale_mtime);
    let evicted = cache.prune_to_budget();
    assert_eq!(evicted, 1, "expired orphan .olean must be cleaned up");
    assert!(
        !orphan_olean.exists(),
        "expired orphan .olean must be deleted by prune_to_budget"
    );

    // 2. Expired orphan `.olean` + expired `.tmp.` alongside a healthy entry
    //    and a fresh `.tmp.` file: expired orphans are removed, fresh `.tmp.`
    //    and healthy entry are preserved.
    let build = tmp.path().join("build");
    fs::create_dir_all(&build).unwrap();
    let good_src = build.join("good.olean");
    fs::write(&good_src, vec![b'g'; 128]).unwrap();
    let good_key = sample_key(&"8".repeat(64), &[]);
    cache
        .store(
            &good_key,
            "ProofMeshTask.Good",
            &good_src,
            &sha256_hex(&[b'g'; 128]),
        )
        .unwrap();

    fs::write(&orphan_olean, vec![b'z'; 400]).unwrap();
    let _ = OpenOptions::new()
        .write(true)
        .open(&orphan_olean)
        .unwrap()
        .set_modified(stale_mtime);
    let stray_tmp = orphan_olean.with_file_name(".stray.olean.tmp.999.1");
    fs::write(&stray_tmp, vec![b't'; 300]).unwrap();
    let _ = OpenOptions::new()
        .write(true)
        .open(&stray_tmp)
        .unwrap()
        .set_modified(stale_mtime);
    let fresh_tmp = orphan_olean.with_file_name(".active.olean.tmp.999.2");
    fs::write(&fresh_tmp, vec![b'f'; 32]).unwrap();

    let evicted2 = cache.prune_to_budget();
    assert_eq!(evicted2, 2);
    assert!(!orphan_olean.exists());
    assert!(!stray_tmp.exists());
    assert!(
        fresh_tmp.exists(),
        "fresh in-flight .tmp must not be deleted"
    );
    assert!(
        cache
            .restore(&good_key, &build.join("good_out.olean"))
            .is_some(),
        "healthy entry within budget should remain after orphan cleanup"
    );

    // 3. Schema v1 metadata in active dir safely misses and is cleaned up.
    let v1_key = sample_key(&"9".repeat(64), &[]);
    let (v1_olean, v1_meta) = cache.entry_paths(&v1_key).unwrap();
    fs::create_dir_all(v1_olean.parent().unwrap()).unwrap();
    fs::write(&v1_olean, b"old-v1-olean").unwrap();
    let old_meta = serde_json::json!({
        "schema": 1,
        "key": v1_key,
        "module_name": "ProofMeshTask.Old",
        "olean_sha256": sha256_hex(b"old-v1-olean"),
        "size_bytes": 12
    });
    fs::write(&v1_meta, old_meta.to_string()).unwrap();
    assert!(
        cache
            .restore(&v1_key, &build.join("v1_out.olean"))
            .is_none(),
        "schema v1 entry must miss under CACHE_FORMAT_VERSION=2"
    );
    assert!(!v1_meta.exists() && !v1_olean.exists());
}

#[cfg(unix)]
#[test]
fn prune_skips_when_another_cache_operation_holds_the_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = OleanCache::open(CacheConfig {
        dir: tmp.path().join("cache"),
        max_bytes: 1,
    })
    .unwrap();
    let held = acquire_cache_lock(cache.root()).unwrap();
    assert!(try_acquire_prune_lock(cache.root()).is_none());
    assert_eq!(cache.prune_to_budget(), 0);
    drop(held);
    assert!(try_acquire_prune_lock(cache.root()).is_some());
}

#[cfg(unix)]
#[test]
fn failed_posix_rename_does_not_remove_existing_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let destination = tmp.path().join("destination");
    fs::create_dir(&destination).unwrap();

    assert!(atomic_write_bytes(&destination, b"new", true).is_err());
    assert!(destination.is_dir());
}

#[test]
fn env_fingerprint_invalidates_on_same_path_baseline_or_lean_change() {
    let tmp = tempfile::tempdir().unwrap();
    let lean_bin = tmp.path().join("fake-lean");
    let base_dir = tmp.path().join("baseline");
    fs::create_dir_all(&base_dir).unwrap();
    fs::write(&lean_bin, b"lean-binary-v1").unwrap();
    fs::write(base_dir.join("BaseLib.olean"), b"olean-v1-same-len").unwrap();

    let lp = [base_dir.canonicalize().unwrap()];
    let fp1 = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0, commit aaa)", &lp).unwrap();
    let fp1_again =
        compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0, commit aaa)", &lp).unwrap();
    assert_eq!(fp1, fp1_again);

    // Same path, same byte length, updated `.olean` content -> different fingerprint.
    fs::write(base_dir.join("BaseLib.olean"), b"olean-v2-same-len").unwrap();
    let fp2 = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0, commit aaa)", &lp).unwrap();
    assert_ne!(fp1, fp2);

    // Same path, updated `lean --version` -> different fingerprint.
    let fp3 = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.1, commit bbb)", &lp).unwrap();
    assert_ne!(fp2, fp3);

    // Unverifiable inputs (including relative LEAN_PATH entries) fail closed.
    assert!(compute_env_fingerprint(&lean_bin, "", &lp).is_err());
    assert!(compute_env_fingerprint(&lean_bin, "Lean 4.36.0", &[]).is_err());
    assert!(
        compute_env_fingerprint(&lean_bin, "Lean 4.36.0", &["relative/lean_path".into()]).is_err()
    );
    assert!(!is_verifiable_baseline_sha256(&"0".repeat(64)));
    assert!(!is_verifiable_baseline_sha256("not-hex"));
    assert!(is_verifiable_baseline_sha256(&"a".repeat(64)));
}

#[cfg(unix)]
#[test]
fn env_fingerprint_tracks_logical_symlink_alias_retargeting() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let lean_bin = tmp.path().join("fake-lean");
    fs::write(&lean_bin, b"lean-bin").unwrap();

    let base_dir = tmp.path().join("lib/lean");
    let a_dir = base_dir.join("A");
    let b_dir = base_dir.join("B");
    fs::create_dir_all(&base_dir).unwrap();
    fs::create_dir_all(&a_dir).unwrap();
    fs::create_dir_all(&b_dir).unwrap();
    fs::write(base_dir.join("Std.olean"), b"std-v1").unwrap();
    fs::write(a_dir.join("Mod.olean"), b"module-from-a").unwrap();
    fs::write(b_dir.join("Mod.olean"), b"module-from-b").unwrap();

    let alias = base_dir.join("S");
    symlink(&a_dir, &alias).unwrap();

    let lp = [base_dir.canonicalize().unwrap()];
    let fp_a = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0)", &lp).unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&b_dir, &alias).unwrap();
    let fp_b = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0)", &lp).unwrap();
    assert_ne!(
        fp_a, fp_b,
        "retargeting S from A to B must change the fingerprint even after A and B were visited"
    );
}

#[cfg(unix)]
#[test]
fn env_fingerprint_fails_closed_on_symlink_cycles() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let lean_bin = tmp.path().join("fake-lean");
    let base_dir = tmp.path().join("lib/lean");
    fs::write(&lean_bin, b"lean-bin").unwrap();
    fs::create_dir_all(&base_dir).unwrap();
    fs::write(base_dir.join("Std.olean"), b"std-v1").unwrap();
    symlink(&base_dir, base_dir.join("Loop")).unwrap();

    let lp = [base_dir.canonicalize().unwrap()];
    let error = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0)", &lp)
        .expect_err("a genuine symlink cycle must fail closed");
    assert!(error.contains("symlink cycle"), "{error}");
}
