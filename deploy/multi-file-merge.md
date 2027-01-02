# Multi-File Lean 4 Lake Whole-Task Merge (`multi_file`)

## Overview

Single-file whole-task verification (`reconcile_merge`) caps the assembled Lean
module at **2 MiB** (and the PostgreSQL read budget at **16 MiB**) so ordinary
tasks stay fast and bounded on the Host and trusted single-file workers.

Large Lean tasks (from 2 MiB up to multi-gigabyte proof trees with thousands of
verified leaves) automatically promote to `tasks.merge_mode = 'multi_file'`
when they reach terminal readiness, except during single-file recovery.

- In either merge mode, the Host checks assembled single-node source against
  the [submission channel limits](../docs/INTERFACE_CONTRACT.md#lean-提交上限).
  The default limit is **2 MiB**. Explicit single-file PMEV submissions can
  reach **8 MiB** when enabled and supported by the receiver.
- During `multi_file` merge, **each rendered Lean module must fit in 4 MiB**.
  A node's proof and helpers must each fit in 4 MiB before rendering, and the
  resulting file must also fit after adding imports, dependency bindings,
  indentation and other generated code. Split oversized nodes before submission.
  This per-module limit is independent of the PMEV draft `modules` limits.
- Tasks already in `multi_file` can replace proofs of equal or greater size
  and keep their mode even if the total later drops below 2 MiB.
- A single-file replan must fit the aggregate fragment budget or strictly
  reduce an existing overage. Replanning an oversized single-file task sets
  `single_file_recovery`.
  Until a successful single-file merge, an attempted promotion records
  `MERGE_FAILED` so the Planner can continue reducing the task.
- When `reconcile_merge` observes either `READ_BYTES > 16 MiB`,
  `assemble_task > 2 MiB`, or an oversized same-host plan, it atomically sets
  `tasks.merge_mode = 'multi_file'` (keeping `status = 'ACTIVE'`) instead of
  marking the task `MERGE_FAILED`.
- A dedicated high-RAM Lean 4 verifier host runs `pm-lake-merge` to stream the
  task from `pm-host`, materialize a deterministic multi-file Lake project,
  compile every node module in parallel topological DAG order inside a
  sandboxed `lean -DautoImplicit=false -o ...` process, run the kernel
  `Audit.lean` check verifying `frozen_statement` and standard axioms only
  (`propext`, `Classical.choice`, `Quot.sound`), and settle via an
  HMAC-SHA256-signed receipt.

## Memory, Sandbox & Security Guarantees

- **O(1) Host RAM**: `GET /internal/multi-merge/tasks/{task_id}/export` streams
  keyset-batched NDJSON (`LIMIT 4` per batch inside a single
  `REPEATABLE READ READ ONLY` snapshot over a bounded channel). `POST .../settle`
  recomputes `manifest_sha256` by streaming nodes in the same O(1)-RAM fashion.
- **Verifier Guard Parity**: Multi-file rendering enforces `check_multi_file_fragment`
  (blocking `run_cmd`, `run_tac`, `run_elab`, `run_meta`, `by_elab`, `elab*`,
  `macro*`, `syntax`, `IO`/`System`/`Lean`/`Elab`/`Meta`/`FS`/`Process`/`Lake`,
  `include_str`, `simproc`, `polyrith`, `bv_decide`, `ofReduce`/`reduceNat`/`reduceBool`,
  `builtin_*`/`register_*`/`declare_*`, `#<cmd>`, `$(`, `%[`, `` `(...| ``,
  `import`, `export`, `unsafe`, `extern`, `implemented_by`, control/invisible
  characters, and unbalanced scopes) while remaining compatible with historical
  file-local `private` helpers.
- **Credential & Sandbox Isolation**:
  - `pm-lake-merge verify` is **strictly credential-free** (never reads auth
    tokens or HMAC keys) and writes an unsigned `VerifyOutcome` JSON for a
    separate trusted `pm-lake-merge sign` / `settle` process.
  - On Linux, `--sandbox bwrap` is the **fail-closed default**, matching
    `ProofMesh-Verifier`'s `pm-executor`: every `lean` child runs under
    `bwrap --unshare-user --unshare-net --unshare-pid --unshare-ipc --unshare-uts --new-session --die-with-parent --cap-drop ALL --clearenv --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp`,
    with `project_dir` strictly read-only, a separate writable `build_dir`,
    `/etc/proofmesh` & `/run/credentials` masked via `--tmpfs`, and any
    `--token-file` / `--receipt-key-file` masked via `--ro-bind /dev/null <path>`.
  - `run-once` / `daemon` load credentials once (preferring `--token-file` and
    `--receipt-key-file` over env vars), immediately scrub `PM_MULTI_MERGE_*`
    from the process environment before spawning any thread/child, and enforce
    `PR_SET_NO_NEW_PRIVS` + `RLIMIT_CORE=0` on every child process.
  - Ubuntu 24.04 with `kernel.apparmor_restrict_unprivileged_userns=1` requires
    an AppArmor profile allowing `bwrap` (matching `ProofMesh-Verifier`
    deployment) or an outer isolated container/systemd unit. Pass
    `--sandbox direct-unsafe` **only** when an outer container/VM already
    isolates the process.
- **Incremental `.olean` Cache & Memory-Aware Concurrency Gate**:
  - `pm-lake-merge` supports a content-addressed module `.olean` cache
    (`--cache-dir`, bounded by `--cache-max-mb`, default `4096` MiB). Cross-run
    caching is **fail-closed**: it is only enabled when an explicit, verifiable
    non-zero 64-hex `--baseline-manifest-sha256` (e.g.
    `sha256sum /path/to/lake-manifest.json`) is supplied **and** the live
    compilation environment (`lean --version`, `lean` binary/sysroot, and actual
    `.olean` artifacts across `LEAN_PATH`) can be fingerprinted. Bare-metal
    `run-once`/`daemon` runs that omit `--baseline-manifest-sha256` default to
    cold builds; Docker (`deploy/lake-merge/entrypoint.sh`) automatically reads
    `/project/lean-toolchain` and hashes `/project/lake-manifest.json`, enabling
    `/work/olean-cache` safely. Keys (`v2`) bind `task_id`, toolchain,
    `baseline_manifest_sha256`, the live `env_fingerprint_sha256` (requiring
    absolute `LEAN_PATH` directories without unverifiable directory symlinks),
    module path, source SHA-256, and a recursive Merkle state commitment over
    every dependency's `(module_name, olean_sha256, merkle_state_sha256)` —
    cryptographically binding the full transitive ancestor closure in O(V + E)
    time even when an intermediate `.olean` stays byte-identical after an
    upstream change. Legacy `v1/` entries are ignored and purged on prune.
    Replanned/retried large proof trees still reuse untouched subtrees while
    in-place Lean/Mathlib baseline updates or edited upstream nodes
    automatically invalidate all transitive descendants. `Audit.lean` (`is_audit
    == true`) is **never** cached, and `cache_dir` is strictly outside
    `project_dir` and `build_dir` so `bwrap` never mounts it.
  - Before admitting additional concurrent `lean` processes (`compiling >= 1`),
    a memory-aware gate (`--min-free-memory-mb`, default `3072` MiB; `0`
    disables) checks Linux `/proc/meminfo` `MemAvailable` and cgroup v2
    `memory.max - (memory.current - inactive_file)` (avoiding page-cache
    self-locking) plus a 10s warmup reservation so `--jobs N` cannot stampede
    full-Mathlib processes onto constrained RAM hosts while never deadlocking
    (`compiling == 0` is always admitted).
- **Anti-Head-of-Line Blocking**: `run-once` and `daemon` isolate errors per
  task — a bad task (export/guard rejection, stale 409, download failure, or
  `infra_fault`) records per-`(task_id, merge_version)` cooldown backoff and
  never blocks subsequent tasks in the queue. Cooldowns reset automatically
  when a planner replans and bumps `merge_version`.
- **Fail-closed defaults**: Leaving `PM_MULTI_MERGE_TOKEN` and
  `PM_MULTI_MERGE_RECEIPT_KEY` unset keeps all `/internal/multi-merge/*` routes
  unmounted (HTTP 404). Both secrets must be at least 32 characters and distinct
  from each other and from `PM_VERIFY_*` secrets.

## Host Environment Variables (`/etc/proofmesh/pm-host.env`)

```bash
# Generate two independent >= 32-byte secrets (e.g. `openssl rand -hex 32`)
PM_MULTI_MERGE_TOKEN=<64-hex-token>
PM_MULTI_MERGE_RECEIPT_KEY=<64-hex-hmac-key>
# Optional comma-separated older receipt keys accepted during key rotation:
# PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS=<previous-64-hex-hmac-key>
```

## One-Click Docker Quickstart (Recommended)

The public multi-arch image `ghcr.io/proofmesh-org/proofmesh-lake-merge`
(linux/amd64 + linux/arm64) bundles `pm-lake-merge` together with Lean
`v4.36.0` and prewarmed Mathlib — no Rust toolchain or Mathlib download
required. Secrets are **never** baked into the image; paste the two Host
secrets into a local `0600` `.env` file on your trusted verifier server.

```bash
# 1. Establish a private tunnel to pm-host (example: SSH port forward)
ssh -fNT -L 127.0.0.1:18788:127.0.0.1:8788 <user>@<host-ip>

# 2. One-click launch (downloads compose.yml, prompts for secrets, auto-sizes RAM)
curl -fsSL https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/main/deploy/lake-merge/up.sh | bash
```

Or manually from `deploy/lake-merge/`:

```bash
cd deploy/lake-merge
cp .env.example .env && chmod 600 .env
# Edit .env to set PM_MULTI_MERGE_HOST_URL, PM_MULTI_MERGE_TOKEN, PM_MULTI_MERGE_RECEIPT_KEY
docker compose up -d
docker compose logs -f
```

> **Prebuilt static binary**: every GitHub Release also includes a stripped,
> static musl `bin/pm-lake-merge` inside `pm-verifier-lanes-linux-amd64.tar.gz`
> for bare-metal `systemd` + `bwrap` deployments below.

## `pm-lake-merge` CLI Usage

Build from source on the verifier host (or extract `bin/pm-lake-merge` from `pm-verifier-lanes-linux-amd64.tar.gz`):

```bash
cargo build --manifest-path rust/Cargo.toml --release -p pm-tools --bin pm-lake-merge
```

### Recommended Two-User Privilege-Separated Pipeline

1. **Trusted exporter** (holds `--token-file`, never invokes `lean`):
   ```bash
   pm-lake-merge export \
     --host-url https://internal-host.example \
     --task-id L-erdos-p1186 \
     --token-file /etc/proofmesh/multi-merge.token \
     --out-dir /var/lib/pm-lake-merge/L-erdos-p1186/project
   ```
2. **Unprivileged sandboxed builder** (zero access to tokens or HMAC keys):
   ```bash
   pm-lake-merge verify \
     --project-dir /var/lib/pm-lake-merge/L-erdos-p1186/project \
     --build-dir /var/lib/pm-lake-merge/L-erdos-p1186/build \
     --lean-bin /opt/lean/bin/lean \
     --lean-path /opt/mathlib:/opt/lean/lib/lean \
     --sandbox bwrap \
     --jobs 16 \
     --lean-threads 2 \
     --memory-mb 12288 \
     --module-timeout-secs 600 \
     --worker-id verifier-lake-01 \
     --outcome-out /var/lib/pm-lake-merge/L-erdos-p1186/outcome.json
   ```
3. **Trusted signer & settler** (holds `--receipt-key-file` / `--token-file`, never invokes `lean`):
   ```bash
   pm-lake-merge sign \
     --outcome /var/lib/pm-lake-merge/L-erdos-p1186/outcome.json \
     --receipt-key-file /etc/proofmesh/multi-merge.key \
     --out /var/lib/pm-lake-merge/L-erdos-p1186/receipt.json

   pm-lake-merge settle \
     --host-url https://internal-host.example \
     --token-file /etc/proofmesh/multi-merge.token \
     --receipt /var/lib/pm-lake-merge/L-erdos-p1186/receipt.json
   ```

### Integrated Sandboxed Daemon (`run-once` / `daemon`)

> **Note on persistent `.olean` cache on bare-metal**: omitting
> `--baseline-manifest-sha256` runs cold builds by default so in-place
> Lean/Mathlib upgrades can never reuse stale artifacts. To opt into
> `<work-dir>/olean-cache` on bare-metal, also pass `--toolchain` and
> `--baseline-manifest-sha256 "$(sha256sum /path/to/lake-manifest.json | awk '{print $1}')"`.

```bash
pm-lake-merge daemon \
  --host-url https://internal-host.example \
  --token-file /etc/proofmesh/multi-merge.token \
  --receipt-key-file /etc/proofmesh/multi-merge.key \
  --sandbox bwrap \
  --poll-secs 30 \
  --jobs 16 \
  --lean-threads 2 \
  --memory-mb 12288 \
  --work-dir /var/lib/pm-lake-merge/work \
  --lean-bin /opt/lean/bin/lean \
  --lean-path /opt/mathlib:/opt/lean/lib/lean \
  --worker-id verifier-lake-01
```

## Example `systemd` Service (`/etc/systemd/system/pm-lake-merge.service`)

```ini
[Unit]
Description=ProofMesh Multi-File Lean 4 Lake Whole-Task Merge Verifier
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=proofmesh
Group=proofmesh
LoadCredential=token:/etc/proofmesh/multi-merge.token
LoadCredential=receipt_key:/etc/proofmesh/multi-merge.key
ExecStart=/opt/proofmesh/bin/pm-lake-merge daemon \
  --host-url https://internal-host.example \
  --token-file %d/token \
  --receipt-key-file %d/receipt_key \
  --sandbox bwrap \
  --lean-bin /opt/lean/bin/lean \
  --lean-path /opt/mathlib:/opt/lean/lib/lean \
  --work-dir /var/lib/pm-lake-merge/work \
  --jobs 16 \
  --lean-threads 2 \
  --memory-mb 12288 \
  --module-timeout-secs 600 \
  --poll-secs 30 \
  --worker-id verifier-lake-01
Restart=on-failure
RestartSec=10
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```
