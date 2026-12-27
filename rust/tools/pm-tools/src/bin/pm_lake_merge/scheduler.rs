//! Parallel topological DAG scheduler for `pm-lake-merge` with content-addressed
//! `.olean` caching and memory-aware concurrency gating.

use super::builder::DagNodeSpec;
use super::cache::{CacheKeyInput, OleanCache};
use super::mem_gate::{MemoryGate, MemoryGateConfig, MemoryProbe};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct SchedulerInput {
    pub modules: Vec<DagNodeSpec>,
    pub src_hashes: BTreeMap<String, String>,
    pub build_dir: PathBuf,
    pub toolchain: String,
    pub baseline_manifest_sha256: String,
    pub env_fingerprint_sha256: String,
    pub jobs: usize,
    pub memory_mb: u32,
    pub min_free_memory_mb: u64,
    pub olean_cache: Option<Arc<OleanCache>>,
}

pub struct SchedulerOutput {
    pub completed: usize,
    pub cached: usize,
    pub failure: Option<(String, String, String)>,
    pub audit_axioms: Option<Vec<String>>,
}

/// Executes a module DAG in parallel topological order.
///
/// - For non-audit modules when `olean_cache` is configured, attempts a
///   verified cache restore directly into `build_dir` without consuming a
///   memory-gate slot or spawning Lean.
/// - `Audit.lean` (`is_audit == true`) is NEVER restored from or stored in the
///   cache and always executes `compile_fn`.
/// - Before every `compile_fn` invocation, acquires a `MemoryGate` slot so
///   `--jobs N` never stampedes RAM on smaller hosts while never deadlocking
///   when `compiling == 0`.
pub fn run_dag_scheduler<P, F>(
    input: SchedulerInput,
    probe: P,
    compile_fn: F,
) -> Result<SchedulerOutput, String>
where
    P: MemoryProbe + 'static,
    F: Fn(&DagNodeSpec) -> Result<Option<Vec<String>>, (String, String, String)>
        + Send
        + Sync
        + 'static,
{
    let total = input.modules.len();
    let mut by_name: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, m) in input.modules.iter().enumerate() {
        by_name.insert(m.module_name.clone(), idx);
    }
    let mut in_degree = vec![0usize; total];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); total];
    let mut dep_indices: Vec<Vec<usize>> = vec![Vec::new(); total];
    for (idx, m) in input.modules.iter().enumerate() {
        for dep in &m.deps {
            let &dep_idx = by_name
                .get(dep)
                .ok_or_else(|| format!("dag.json missing dependency {dep}"))?;
            dependents[dep_idx].push(idx);
            dep_indices[idx].push(dep_idx);
            in_degree[idx] += 1;
        }
    }

    struct State<P: MemoryProbe> {
        ready: VecDeque<usize>,
        in_degree: Vec<usize>,
        in_flight: usize,
        compiling: usize,
        completed: usize,
        cached: usize,
        olean_hashes: Vec<Option<String>>,
        mem_gate: MemoryGate<P>,
        failure: Option<(String, String, String)>,
        audit_axioms: Option<Vec<String>>,
    }

    let mut ready = VecDeque::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            ready.push_back(idx);
        }
    }

    let mem_gate = MemoryGate::new(
        MemoryGateConfig::from_limits(input.min_free_memory_mb, input.memory_mb),
        probe,
    );
    let shared = Arc::new((
        Mutex::new(State {
            ready,
            in_degree,
            in_flight: 0,
            compiling: 0,
            completed: 0,
            cached: 0,
            olean_hashes: vec![None; total],
            mem_gate,
            failure: None,
            audit_axioms: None,
        }),
        Condvar::new(),
    ));

    let workers = input.jobs.max(1).min(total.max(1));
    let modules = Arc::new(input.modules);
    let dependents = Arc::new(dependents);
    let dep_indices = Arc::new(dep_indices);
    let src_hashes = Arc::new(input.src_hashes);
    let build_dir = Arc::new(input.build_dir);
    let toolchain = Arc::new(input.toolchain);
    let baseline_sha = Arc::new(input.baseline_manifest_sha256);
    let env_fingerprint_sha = Arc::new(input.env_fingerprint_sha256);
    let olean_cache = input.olean_cache;
    let compile_fn = Arc::new(compile_fn);

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let shared = Arc::clone(&shared);
        let modules = Arc::clone(&modules);
        let dependents = Arc::clone(&dependents);
        let dep_indices = Arc::clone(&dep_indices);
        let src_hashes = Arc::clone(&src_hashes);
        let build_dir = Arc::clone(&build_dir);
        let toolchain = Arc::clone(&toolchain);
        let baseline_sha = Arc::clone(&baseline_sha);
        let env_fingerprint_sha = Arc::clone(&env_fingerprint_sha);
        let olean_cache = olean_cache.clone();
        let compile_fn = Arc::clone(&compile_fn);

        handles.push(std::thread::spawn(move || loop {
            let next_job = {
                let (lock, cvar) = &*shared;
                let mut st = lock.lock().unwrap();
                loop {
                    if st.failure.is_some() {
                        return;
                    }
                    if let Some(idx) = st.ready.pop_front() {
                        st.in_flight += 1;
                        let m = &modules[idx];
                        let cache_key = if olean_cache.is_some() && !m.is_audit {
                            src_hashes.get(&m.rel_path).and_then(|src_sha| {
                                let mut deps = Vec::with_capacity(dep_indices[idx].len());
                                for &d in &dep_indices[idx] {
                                    deps.push((
                                        modules[d].module_name.clone(),
                                        st.olean_hashes[d].clone()?,
                                    ));
                                }
                                Some(OleanCache::compute_key(&CacheKeyInput {
                                    toolchain: &toolchain,
                                    baseline_manifest_sha256: &baseline_sha,
                                    env_fingerprint_sha256: &env_fingerprint_sha,
                                    module_name: &m.module_name,
                                    rel_path: &m.rel_path,
                                    source_sha256: src_sha,
                                    dep_olean_sha256s: &deps,
                                }))
                            })
                        } else {
                            None
                        };
                        break Some((idx, cache_key));
                    }
                    if st.in_flight == 0 {
                        break None;
                    }
                    st = cvar.wait(st).unwrap();
                }
            };
            let Some((idx, cache_key)) = next_job else {
                return;
            };
            let m = &modules[idx];
            let olean_dest = build_dir.join(&m.olean_rel_path);

            // Fast path: restore verified `.olean` from cache without spawning Lean.
            if let (Some(cache), Some(key)) = (&olean_cache, &cache_key) {
                if let Some(olean_sha) = cache.restore(key, &olean_dest) {
                    let (lock, cvar) = &*shared;
                    let mut st = lock.lock().unwrap();
                    st.in_flight -= 1;
                    st.completed += 1;
                    st.cached += 1;
                    st.olean_hashes[idx] = Some(olean_sha);
                    if st.completed % 250 == 0 {
                        eprintln!(
                            "[pm-lake-merge] verified {}/{total} ({} cached, {})",
                            st.completed, st.cached, m.module_name
                        );
                    }
                    for &dep_idx in &dependents[idx] {
                        st.in_degree[dep_idx] -= 1;
                        if st.in_degree[dep_idx] == 0 {
                            st.ready.push_back(dep_idx);
                        }
                    }
                    cvar.notify_all();
                    continue;
                }
            }

            // Acquire memory-gated compilation slot before invoking Lean.
            let launch_token = {
                let (lock, cvar) = &*shared;
                let mut st = lock.lock().unwrap();
                loop {
                    if st.failure.is_some() {
                        st.in_flight -= 1;
                        cvar.notify_all();
                        return;
                    }
                    let now = Instant::now();
                    let active = st.compiling;
                    if st.mem_gate.can_admit(active, now) {
                        st.compiling += 1;
                        break st.mem_gate.record_launch(now);
                    }
                    let (guard, _) = cvar.wait_timeout(st, Duration::from_millis(250)).unwrap();
                    st = guard;
                }
            };

            let res = compile_fn(m);
            let stored_hash = match (&res, &olean_cache, &cache_key) {
                (Ok(_), Some(cache), Some(key)) => {
                    match cache.store(key, &m.module_name, &olean_dest) {
                        Ok(h) => Some(h),
                        Err(e) => {
                            eprintln!(
                                "[pm-lake-merge] warning: failed to cache {}: {e}",
                                m.module_name
                            );
                            None
                        }
                    }
                }
                _ => None,
            };

            let (lock, cvar) = &*shared;
            let mut st = lock.lock().unwrap();
            st.compiling -= 1;
            st.mem_gate.record_finish(launch_token);
            st.in_flight -= 1;
            match res {
                Ok(maybe_axioms) => {
                    st.completed += 1;
                    st.olean_hashes[idx] = stored_hash;
                    if let Some(ax) = maybe_axioms {
                        st.audit_axioms = Some(ax);
                    }
                    if st.completed % 250 == 0 || m.is_audit {
                        eprintln!(
                            "[pm-lake-merge] verified {}/{total} ({} cached, {})",
                            st.completed, st.cached, m.module_name
                        );
                    }
                    for &dep_idx in &dependents[idx] {
                        st.in_degree[dep_idx] -= 1;
                        if st.in_degree[dep_idx] == 0 {
                            st.ready.push_back(dep_idx);
                        }
                    }
                }
                Err(fail) => {
                    if st.failure.is_none() {
                        st.failure = Some(fail);
                    }
                }
            }
            cvar.notify_all();
        }));
    }

    for h in handles {
        h.join().map_err(|_| "worker thread panicked".to_owned())?;
    }
    if let Some(cache) = &olean_cache {
        let evicted = cache.prune_to_budget();
        if evicted > 0 {
            eprintln!("[pm-lake-merge] pruned {evicted} old olean cache entries");
        }
    }

    let st = shared.0.lock().unwrap();
    Ok(SchedulerOutput {
        completed: st.completed,
        cached: st.cached,
        failure: st.failure.clone(),
        audit_axioms: st.audit_axioms.clone(),
    })
}
