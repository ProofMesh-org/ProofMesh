# Multi-File Lean 4 Lake Whole-Task Merge (`multi_file`)

## Overview

Single-file whole-task verification (`reconcile_merge`) caps the assembled Lean
module at **2 MiB** (and the PostgreSQL read budget at **16 MiB**) so ordinary
tasks stay fast and bounded on the Host and trusted single-file workers.

Large Lean tasks (from 2 MiB up to multi-gigabyte proof trees with thousands of
verified leaves) automatically promote to `tasks.merge_mode = 'multi_file'`
when they reach terminal readiness:

- Individual node submissions (`submit_proof`, `decompose_node`, `replan_node`,
  `verify_draft`) remain capped at **2 MiB per node**, while whole-task
  accumulation has no 2 MiB cap.
- When `reconcile_merge` observes either `READ_BYTES > 16 MiB` or
  `assemble_task > 2 MiB` (or an oversized same-host plan), it atomically sets
  `tasks.merge_mode = 'multi_file'` (keeping `status = 'ACTIVE'`) instead of
  marking the task `MERGE_FAILED`.
- A dedicated high-RAM Lean 4 verifier host runs `pm-lake-merge daemon` to
  stream the task from `pm-host`, materialize a deterministic multi-file Lake
  project, compile every node module in parallel topological DAG order
  (`lean -DautoImplicit=false -o ...`), run the kernel `Audit.lean` check
  verifying `frozen_statement` and standard axioms only
  (`propext`, `Classical.choice`, `Quot.sound`), and settle via an
  HMAC-SHA256-signed receipt.

## Memory & Security Guarantees

- **O(1) Host RAM**: `GET /internal/multi-merge/tasks/{task_id}/export` streams
  keyset-batched NDJSON (`LIMIT 4` per batch inside a single
  `REPEATABLE READ READ ONLY` snapshot over a bounded channel). `POST .../settle`
  recomputes `manifest_sha256` by streaming nodes in the same O(1)-RAM fashion.
- **Zero-trust settlement**: Receipts are canonical sorted-key JSON signed with
  `HMAC-SHA256("pm-multi-merge-v1\n" || canonical_payload)` using
  `PM_MULTI_MERGE_RECEIPT_KEY` (with optional rotation via
  `PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS`).
- **Fail-closed defaults**: Leaving `PM_MULTI_MERGE_TOKEN` and
  `PM_MULTI_MERGE_RECEIPT_KEY` unset keeps all `/internal/multi-merge/*` routes
  unmounted (HTTP 404). Both secrets must be at least 32 characters and distinct
  from each other and from `PM_VERIFY_*` secrets.
- **Reverse-proxy exposure**: Keep `/internal/multi-merge/*` off public ingress
  or restrict to a private tunnel/WireGuard/VPN/mTLS allowlist plus the bearer
  token.

## Host Environment Variables (`/etc/proofmesh/pm-host.env`)

```bash
# Generate two independent >= 32-byte secrets (e.g. `openssl rand -hex 32`)
PM_MULTI_MERGE_TOKEN=<64-hex-token>
PM_MULTI_MERGE_RECEIPT_KEY=<64-hex-hmac-key>
# Optional comma-separated older receipt keys accepted during key rotation:
# PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS=<previous-64-hex-hmac-key>
```

## `pm-lake-merge` CLI Usage

Build on the verifier host:

```bash
cargo build --manifest-path rust/Cargo.toml --release -p pm-tools --bin pm-lake-merge
```

### Subcommands

1. **Offline export** (NDJSON file -> reproducible multi-file Lake project + `manifest_sha256`):
   ```bash
   pm-lake-merge export --input task.ndjson --out-dir /tmp/task-lake
   ```
2. **Offline verify** (compile DAG in parallel + run `Audit.lean` + emit receipt JSON):
   ```bash
   pm-lake-merge verify \
     --project-dir /tmp/task-lake \
     --lean-bin /opt/lean/bin/lean \
     --lean-path /opt/mathlib:/opt/lean/lib/lean \
     --jobs 16 \
     --lean-threads 2 \
     --memory-mb 12288 \
     --module-timeout-secs 600 \
     --worker-id verifier-lake-01 \
     --sign-receipt-out /tmp/receipt.json
   ```
3. **Single pass against `pm-host`** (reads `PM_MULTI_MERGE_TOKEN` and `PM_MULTI_MERGE_RECEIPT_KEY` from environment):
   ```bash
   pm-lake-merge run-once \
     --host-url https://internal-host.example \
     --work-dir /var/lib/pm-lake-merge/work \
     --lean-bin /opt/lean/bin/lean \
     --lean-path /opt/mathlib:/opt/lean/lib/lean \
     --worker-id verifier-lake-01
   ```
4. **Long-running daemon**:
   ```bash
   pm-lake-merge daemon \
     --host-url https://internal-host.example \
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
EnvironmentFile=/etc/proofmesh/pm-lake-merge.env
ExecStart=/opt/proofmesh/bin/pm-lake-merge daemon \
  --host-url https://internal-host.example \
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
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```
