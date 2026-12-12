# Verifier execution matrix (#500)

The original Linux x86-64 suite at `827f72ea6cee` covers [trusted local probes](../rust/crates/pm-executor/). Keep the [Python `Verifier`](../proofmesh/verifier.py)
behind [`local_verifier`](../proofmesh/executor.py) for submission verification.
Rust exposes separate import, memory and compiler APIs. A clean header or a
`ProbeOutcome::Checked` does not authorize a submission.

Use only the fixed synthetic fixtures below, a trusted compiler and a private
workspace held stable throughout each probe. Process limits provide no filesystem
or network isolation. Do not supply member source, job payloads, real projects,
credentials or downloaded artifacts.

## Strict L1 and local Lake builds

[`verification::Verifier`](../rust/crates/pm-executor/src/verification.rs) accepts operator-owned absolute paths, baseline pins, a stable workspace lock and per-call limits. `verify` takes a single source, one to 128 evaluator-supplied frozen signatures (up to 16 KiB each), allowed imports and an optional module to exclude from imports. The caller owns admission, filesystem and network isolation, concurrency slots and the cancellation flag. No Worker automatically runs a lease through this API. Keep existing deployment controls and the previous executor for unsupported jobs.

| Path | Evidence required | Measured result on Linux x86-64 |
| --- | --- | --- |
| Strict root-level L1 | Single file up to 2 MiB, allowed header, strict tokens, bounded local options, one exact visible definition per signature, pinned compiler and one axiom report per target | Lean 4.36.0 matched Python on a valid theorem, a false goal, syntax error, unknown identifier and forbidden placeholder. The comparison covers `ok`, `guard_ok`, `compiler_checked`, execution class and the 300-character whitespace-normalized digest after replacing the temporary proof filename with `<stdin>`. |
| L1 template | `verify_template` requires a matching frozen signature, measured compiler version and one generated execution marker. The separate `TemplateResult` reports elaboration only. | The placeholder, unknown identifier and complete template matched the Python flags, class and normalized digest. A placeholder still fails strict verification. |
| Independent AXIOMS | `check_axioms` requires exactly one visible local theorem with the requested name. | Valid, placeholder and false-goal samples matched Python on the verdict, guard, compiler evidence and class. An imported name alone was rejected. |
| Environment | `check_environment` compiles a fixed theorem with validated operator-provided imports and measures the version. | Rust and Python both returned 4.36.0 after importing the built fixture. A missing module and malformed import gave `ENV_FAULT`. This does not grant admission. |
| Two frozen declarations | Both reports in order, allowing only `propext`, `Classical.choice` and `Quot.sound` | Python `verify_module` gave `VERIFIED` and `COMPILE_FAILED` on the same two samples. Rust agreed on success and compiler evidence. Simulated missing or duplicate reports, forbidden first axiom and success with a source error all failed. |
| `build_module` | Trusted local Lake project, pinned manifest and toolchain, matching Lake Lean version, zero build exit and a nonempty regular `.olean` in the local build tree | Four simultaneous requests against a fresh fixture completed under one exclusive writer lock. `lake env` and the previous Python executor both imported the object and checked a dependent theorem. Lake manages incremental recompilation. |
| Cancellation and budget | Shared reader lock, exclusive builder lock, end-to-end deadline, combined stdout/stderr budget, process group cleanup | Cancellation gave `TRANSPORT`, timeout gave `RESOURCE_LIMIT`, a missing tool gave `ENV_FAULT`. Each excluded the attempt from the job outcome. The synthetic compiler PID disappeared and another call succeeded. |

`verify` uses anonymous stdin and returns a bounded diagnostic (4096 characters), digest, elapsed duration and execution flags. Only success or `LEAN_DIAG` counts toward the job outcome. A missing version measurement, even on a nonzero compiler exit, cannot establish a definitive proof verdict. A lock file persists by design. Keep all cooperating readers and writers on the same inode. Do not delete the lock or reuse the tree with another writer protocol. After a supervisor crash, drain the deployment's process group or container and check the workspace before restarting. Lake owns its own partial build products. No recovery code removes unrelated files.

A separate writer process exited with code 23 while holding a lock and anonymous input. The waiting reader hit its deadline, the next writer reused the original inode and only the lock remained. This fixture does not simulate a supervisor dying with a running compiler.

The supported subset excludes arbitrary namespace layouts, global simp rewrites, evaluator suffixes, large multi-file preflight and certificate exports with overlays. It cannot establish sandbox readiness or full Worker compatibility. Roll back by stopping new dispatch, draining children, preserving the pinned project and samples and restoring the previous executor.

### Operator settings

[`settings::Options`](../rust/crates/pm-executor/src/settings.rs) fills omitted `node` and `ops` flags. Node requests one slot without build jobs or a short-slot reservation. Ops requests builds and reserves a short slot. Neither implies admission. Explicit values win. Pass the measured host core count, cgroup `cpu.max` and per-slot hard memory limit to `slot`. It divides available cores by concurrency with a minimum of one thread and reserves 15 percent memory headroom. The reference inputs `8g`, `12G` and `512m` yielded `-M` values of 6963, 10444 and 435 respectively in both implementations. Malformed supplied quotas fail closed. The caller chooses deadlines and enforces the deployment limits. Legacy defaults are 180 seconds for L1 and 930 seconds for L2.

`Toolchain::resolve` considers operator config, environment and then the pinned release. It reports invalid overrides by source without echoing values. Discovery supports the baseline's three-component releases and numeric `-rc` suffixes. A candidate path under the supplied home directory still needs the pinned workspace and compiler measurement. Custom build suffixes supported by the legacy doctor remain outside the baseline contract.

### Scoped declarations, L2 and certificate checks

The [scope resolver](../rust/crates/pm-executor/src/scope.rs) handles balanced line-oriented sections and the merger's `ProofMesh.Node_<id>.goal` layout. A single matching theorem must remain visible after masking comments. Unknown or ambiguous scopes return an environment failure. Both implementations accepted the nested fixture and `noncomputable local instance`. Both allowed `local noncomputable instance` through the static check, then reported `LEAN_DIAG` from Lean 4.36.0.

`Verifier::preflight` takes a heavy-tier configuration and an explicitly installed [toolkit launcher](../rust/crates/pm-executor/src/preflight.rs). It requires a single named `Conjectures.Area.Module` theorem, a matching target and a Lake environment. The launcher receives a temporary source path, repository, module, relative path and sorted community imports. A deployment using the upstream Python guard needs its own interpreter and launcher. The guard receives at most 120 seconds. Its output and elapsed time reduce the remaining compiler budget. Missing, rejected, overflowing and stalled guard fixtures all stopped before Lean. The successful launcher fixture handed a valid and an invalid sample to real Lean. Both matched the Python preflight verdict and compiler flags. No official toolkit or heavy Worker was exercised.

[`certificate::export`](../rust/crates/pm-executor/src/certificate.rs) takes a separately pinned source hash and proposition. It runs strict verification, builds an isolated module and uses the pinned project's `checklemma` with explicit argv. It requires a single `MODULES` line naming the target, unique qualified dependencies, regular files with valid headers and a successful final check. It rereads the result, dependency digests and statement before returning a `CertificateArtifact`. This path limits each artifact to 8 MiB and the aggregate to 64 MiB. The deployment must enforce scratch disk, CPU, process count and memory limits. The synthetic checker and compiler are fixtures only. They do not produce real certificates. The source, leaf and dependency digests matched a separate Python reader fixture. Duplicate, malformed, changed and missing evidence, symlinks, failure and timeout returned no artifact. Each fixture workspace was removed.

```sh
cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-executor --lib --test verification --test certificate
```

Use the full comparison below for the optional real Lean examples. Keep the old execution path for unsupported inputs and until the deployment sandbox, actual toolkit and checker have been verified separately.

### Private overlay builds on Linux

[`overlay::prepare`](../rust/crates/pm-executor/src/overlay.rs) consumes an independently authorized dependency-ordered plan, fetched registry manifests and a caller-measured inventory. The caller must supply an isolated compiler environment, the correct Mathlib revision, exact audited static builds, and a dedicated private cache owned by the Worker outside the Lake tree. The cache does not download code, grant trust, measure the inventory or check a lease. Only use trusted modules inside that isolation boundary. Do not share a cache across trust domains. Keep the base project and inventory immutable for the lifetime of the prepared handle.

The adapter validates source and version SHA-256, toolchain, dependency order and static build pins. It accepts the historical source-only identity and hashes the full version into the local key. The cache uses a separate Rust layout, with keys bound to project, tool paths, manifest, revision, architecture and dependency artifacts. The public `verify_with_overlays` API accepts an opaque preparation result. It checks the artifact hashes again before starting Lean. A local digest detects corruption, but supplies no authenticity if another writer can change both data and digest.

Lake 5.0.0 places project paths before inherited `LEAN_PATH`. The adapter reads that environment using the pinned Lake and `/usr/bin/printenv`, rejects conflicting module names and invokes the absolute compiler with only the explicitly constructed search path. All cooperating builders share a stable cache lock. Each module publishes a complete directory by rename. A failed batch can retain valid dependencies. The next exclusive builder removes only private `.pm-build-` directories with a 12-character generated suffix and a regular empty `.pm-staging` marker. Unmarked directories and the stable lock remain. On rollback, drain compilers and use the previous executor with its own cache.

The [overlay tests](../rust/crates/pm-executor/tests/overlay.rs) use two fixed Python registry version vectors, a standalone Lake project and one dependent theorem. Two concurrent prepares produced two published directories. Wrong order, missing build evidence, an overlapping static module, a later conflicting base object, a failed compile and a damaged artifact were rejected. The optional real test uses the same environment variables as the module comparison below. Select it with `cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-executor --test overlay -- --include-ignored`.

### Reproduce the strict module comparison

Use a dependency-free synthetic project, the real Lean and Lake 4.36.0 binaries and a Python environment with the reference verifier dependencies. The test creates its own project and invokes `lake update` there. Only fixed test constants run directly on the host. No member input is read.

```sh
export PM_EXECUTOR_LEAN_BIN="$HOME/.elan/toolchains/leanprover--lean4---v4.36.0/bin"
export PM_EXECUTOR_PYTHON="$(command -v python3)"
export PM_GUARD_REFERENCE_PYTHON="$PM_EXECUTOR_PYTHON"
cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-executor -- --include-ignored --test-threads=1
```

The fixture uses `-M 512 -j 1`, 400000 heartbeats, a 64 KiB combined output budget and a 20 second deadline per request. The cold Lake run reached its deadline under an 8 GiB virtual address limit on this machine. With a 16 GiB limit it completed. This is a per-process address-space ceiling, independent of physical memory and admission tiers. The local run includes the optional real compiler and legacy reference checks. CI can run the simulated tests without the optional toolchain by omitting `--include-ignored`.

## Original probe comparisons

**Paired** means the test used the same inputs on both sides. **Separate**
means each implementation ran its own fixtures. **Rust only** identifies
assertions with no Python comparison.

| Rust entry point | Python reference | Observed scope and limits |
| --- | --- | --- |
| [`guard::check_import_header`](../rust/crates/pm-executor/src/guard.rs) | [`check_lean_source`](../proofmesh/guard.py) with `single_file=True, require_theorem=False` | **Paired** on 12 [text fixtures](../rust/crates/pm-executor/tests/guard.rs). Ordered imports including duplicates and ordered errors matched for comments, control characters, malformed and late imports, import policy and a file one byte over 2 MiB. **Rust only** accepted exactly 2 MiB and rejected community limits 0 and 1025. |
| [`capacity::sample_memory`, `MemoryPressure`](../rust/crates/pm-executor/src/capacity.rs) | [`sample_memory`, `MemoryPressure.status`](../proofmesh/capacity.py) | **Separate** [Rust](../rust/crates/pm-executor/tests/capacity.rs) and [Python](../tests/test_capacity.py) fixtures covered v1 preference on hybrid hosts, v2 inactive-file accounting, missing or invalid stats, host and ancestor bounds, pause at 1 GiB and recovery after three spaced samples at 5 GiB. |
| [`run`](../rust/crates/pm-executor/src/linux.rs) | `run_compiler` | **Separate**. [Rust lifecycle tests](../rust/crates/pm-executor/tests/lifecycle.rs) checked stdin, absent `HOME`, per-process `RLIMIT_AS` and group cleanup on timeout, cancellation and normal exit. [Python cleanup tests](../tests/test_compiler_cleanup.py) checked redirected children after launcher success with and without an output budget. |
| [`run_cache_build`](../rust/crates/pm-executor/src/lib.rs) | `CompileLock`, `WorkspaceLock`, `Verifier.build_module` | **Separate**. Four Rust callers shared one persistent lock path. Their script checked the cache under the lock and built once. The [Python lock tests](../tests/test_worker_compile_lock.py) exercised reader/writer exclusion and parallel readers. No Lake build or artifact publication was compared. |
| [`run_trusted_probe`](../rust/crates/pm-executor/src/probe.rs) | `Verifier.verify` with a frozen signature | **Paired** on four Lean cases below. **Rust only** in lifecycle tests. A missing tool and a silent successful exit gave `ENV_FAULT`. A simulated `sorryAx` report gave `LEAN_DIAG`. |
| [`run_baseline_probe`](../rust/crates/pm-executor/src/baseline.rs) | `verify_toolchain_baseline`, `Verifier.check_environment`, [`matching_lean_version`](../proofmesh/verifier_health.py), then `Verifier.verify` | **Paired** on five Lean cases below. Rust measures the compiler version in the invocation that audits the target. Python runs a separate self-check. The fixture pins `lean-toolchain`, SHA-256 of the exact `lake-manifest.json` bytes and a synthetic project revision. |
| `Termination`, `ProbeOutcome`, [`ExecutionClass`](../rust/crates/pm-domain/src/verifier.rs) | [`VerifyResult.receipt`, `apply_execution_class`](../proofmesh/verifier_contract.py) | **Paired** for `checked` and `LEAN_DIAG` labels only. Raw `TimedOut`, `OutputLimit` and `Cancelled` tests do not establish probe-level `RESOURCE_LIMIT` or `TRANSPORT` parity. [Python core tests](../tests/test_verifier_core.py) separately simulate memory-abort diagnostics and check receipt flags. |

Three boundaries matter when interpreting these tests.

- With an allowlist, the guard fixture rejected an unlisted import and a self-import.
  With `None` it skipped both checks. The distinct `Conjectures.*` limit applied either way.
- The Rust boundary fixture stayed active at 3 GiB and paused one byte below.
  After missing and low readings, three consecutive 3.5 GiB samples resumed it.
  Shared cgroup counters cannot identify which job experienced an OOM kill.
- Rust's shared stdout/stderr budget produced `OutputLimit` and retained 37 bytes
  for continuous stderr. In step 2 a Python child writes 42 bytes to stderr.
  Bounded `run_compiler` retains 37, reports truncation and returns exit code 0.

**Rust-only baseline checks.** The [synthetic compiler](../rust/crates/pm-executor/tests/baseline.rs)
never ran for missing metadata, a different toolchain, a CRLF-to-LF manifest
change or a conflicting revision. Each yielded `ENV_FAULT`. With matching pins,
an absent revision marker allowed the simulated success, leaving the revision
unconfirmed. Missing or wrong version output and another declaration's axiom
report yielded `ENV_FAULT`. With real Lean 4.36.0 and a synthetic 4.35.0 pin,
both the valid and false declarations yielded `ENV_FAULT` in Rust.

### Python responsibilities outside the Rust probe API

| Python surface | Limit of this comparison |
| --- | --- |
| `prepare_source`, `check_scoped_fragment`, `verify_template`, L1 `verify` | The header check omits forbidden tokens, scoped options, theorem and signature checks, fragment hygiene and multi-file rules. Mock and placeholder-permitting modes have no Rust probe equivalent here. |
| `check_axioms` (`AXIOMS`), `preflight` (L2), `verify_module`, `certificate_export` | One named declaration per probe. No job verification, toolkit preflight, multi-target contract evaluation or certificate export. |
| [Inventory](../proofmesh/verifier_inventory.py), [overlays](../proofmesh/overlays.py), `build_module`, `compile_overlay` | Pin checks and a cooperating writer lock do not verify package contents, build identities, overlay resolution or reader consistency during publication. |
| `slot_limits`, sandbox selection and `VerifyResult` | No comparison of slot scheduling, isolation, diagnostic text, retryability, job accounting, timings or resource evidence. Worker admission, leases and reporting are outside [#500](493-python-inventory.md). |

## Same-source Lean results

Each populated result is the label asserted for **both** implementations.
A dash means the fixture was absent from that test. The harness maps Rust
`Checked` and Python `ok and compiler_checked` to `checked`. On failure it
compares the class. The declaration column omits the `theorem goal :` prefix.

| Synthetic declaration `goal` | [lean_parity](../rust/crates/pm-executor/tests/lean_parity.rs) | [baseline](../rust/crates/pm-executor/tests/baseline.rs) |
| --- | --- | --- |
| `True := by trivial` | `checked` | `checked` |
| `(True = True) := propext Iff.rfl` | — | `checked` |
| `False := by trivial` | `LEAN_DIAG` | `LEAN_DIAG` |
| `True := by exact (` | `LEAN_DIAG` | — |
| `True := by sorry` | `LEAN_DIAG` | `LEAN_DIAG` |
| `axiom extra : True` followed by `True := extra` | — | `LEAN_DIAG` |

Equal labels can hide different rejection stages. Python's strict guard rejects
`sorry` and `axiom` before calling `lake env lean` on a file. Rust takes a
declaration name, appends `#print axioms` and runs `lean --stdin`. Its API
has no frozen-signature argument. Both Rust fixtures use `-M 512 -j 1`,
a 64 KiB output budget and an 8 GiB per-process address-space ceiling.
The Rust timeout is 20 seconds in `lean_parity` and 10 seconds in `baseline`.

## Reproduce from the repository root

Use Linux with procfs, an executable `rust/target`, `/bin/sh` with `ulimit -v`
and the locked crates already cached. The [workspace](../rust/Cargo.toml)
declares Rust 1.88.0 and [Python metadata](../pyproject.toml) requires Python
3.11+ and pytest 8+ for development. The local run used Rust 1.100.1,
Python 3.14.10 and pytest 9.2.0. No Host, database or Worker service is needed.

### 1. Text, process, memory and simulated compiler fixtures

Set `PM_GUARD_REFERENCE_PYTHON` as shown to activate the Python comparison.
Without it, the guard tests check only Rust expectations.

```sh
(
  set -eu
  mkdir -p rust/target
  export TMPDIR="$PWD/rust/target" CARGO_TARGET_DIR="$PWD/rust/target"
  PM_GUARD_REFERENCE_PYTHON="$(command -v python3)" \
    cargo test --offline --locked -j 1 --manifest-path rust/Cargo.toml -p pm-executor \
      --test guard --test capacity --test lifecycle --test baseline --test lean_parity \
      -- --test-threads=1
  PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 python3 -B -m pytest -q -p no:cacheprovider \
    tests/test_capacity.py tests/test_compiler_cleanup.py tests/test_verifier_core.py \
    tests/test_worker_compile_lock.py::test_workspace_lock_serializes_builders_and_allows_readers \
    tests/test_worker_compile_lock.py::test_workspace_lock_allows_parallel_readers \
    -k 'not test_admission_url_tier_and_digest_contracts'
)
```

Observed 13 Rust passes (2 guard, 6 capacity, 4 lifecycle, 1 baseline) and
2 ignored Lean comparisons. Python reported 24 passed and 1 deselected.

### 2. Check Python source rejection and diagnostic truncation

The static check distinguishes a false proof that passes source preparation
from forbidden tokens and a mismatched signature. The only child here is a
fixed Python stderr writer. Expect `Python boundary checks passed`.

```sh
TMPDIR="$PWD/rust/target" python3 -B - <<'PY'
from io import BytesIO
from sys import executable
from proofmesh.verifier import run_compiler
from proofmesh.verifier_contract import prepare_source

def prepare(source, signature="theorem goal : True"):
    _, guard, errors = prepare_source(source, signature, allow_sorry=False,
        target_module=None, allowed_imports=(), l2=False, audit_target="goal")
    return guard, errors

signature = "theorem goal : False"
assert prepare(signature + " := by trivial", signature)[1] == []
for source, token in [("theorem goal : True := by sorry", "sorry"),
                      ("axiom extra : True\ntheorem goal : True := extra", "axiom")]:
    guard, errors = prepare(source)
    assert not guard.ok and errors and [f["token"] for f in guard.findings] == [token]
guard, errors = prepare("theorem goal : True := by trivial", signature)
assert guard.ok and errors == ["expected exactly one frozen theorem signature"]

log, truncated = BytesIO(), []
code, _ = run_compiler(
    [executable, "-I", "-S", "-c", "import sys\nsys.stderr.write('abcdef' * 7)"],
    output=log, cwd=None, timeout=5, local=True, max_output_bytes=37,
    on_truncate=lambda: truncated.append(True),
)
assert code == 0 and truncated and log.getvalue() == (b"abcdef" * 7)[:37]
print("Python boundary checks passed")
PY
```

### 3. Opt in to the two real compiler comparisons

Use the absolute directory containing the **installed Lean 4.36.0 and matching
Lake binaries**. Adjust `bin` for a different installation. Skip this block if
only download shims are available. Both harnesses run Lean on trusted constants
without a submission sandbox. The baseline test runs `lake update` in a fresh
dependency-free fixture. Cargo's `--offline` applies only to Cargo. Keep the
fixture unchanged and both revision overrides empty so its marker is used.

```sh
(
  set -eu
  bin="$HOME/.elan/toolchains/leanprover--lean4---v4.36.0/bin"
  "$bin/lean" --version
  "$bin/lake" --version
  mkdir -p rust/target
  TMPDIR="$PWD/rust/target" CARGO_TARGET_DIR="$PWD/rust/target" \
    PROOFMESH_PROJECT_REVISION= PROOFMESH_IMAGE_REVISION= \
    PROOFMESH_COMPILE_LOCK_PATH="$PWD/rust/target/pm-executor-fixture.lock" \
    PM_EXECUTOR_LEAN_BIN="$bin" PM_EXECUTOR_PYTHON="$(command -v python3)" \
    cargo test --offline --locked -j 1 --manifest-path rust/Cargo.toml -p pm-executor \
      --test baseline --test lean_parity -- --ignored --test-threads=1
)
```

Observed one pass in each target, covering the nine paired cases above.
An ignored or filtered test supplies no evidence for that comparison.
