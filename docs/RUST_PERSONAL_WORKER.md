# Standalone Rust personal Worker

The Linux `--personal` mode runs one personal `DRAFT` / `L1` / `SHORT` slot with protocol 1 and the `lean` backend. It advertises the `basic` tier, 8g memory tier and no Mathlib, extensions, overlays or shared admission. Use only the dedicated isolated deployment model. The opt-in setting records the operator's choice and does not create a sandbox. Keep real credentials and production jobs out of fixture runs. No automatic update, shared, long, heavy, build or certificate work is enabled.

## Select the native artifact

Build on the intended architecture. Keep separate release directories for each OS, architecture and Worker version. The version alone cannot select an artifact because the Python and Rust builds both report 0.1.0. Verify the downloaded digest against an independently trusted release record before executing a binary. `--bundle-info` describes the running executable and cannot authenticate the download.

```sh
cargo build --release --offline --locked --manifest-path rust/Cargo.toml -p pm-worker --bin pm-worker
export PM_WORKER_BINARY="$PWD/rust/target/release/pm-worker"
"$PM_WORKER_BINARY" --version
"$PM_WORKER_BINARY" --bundle-info > rust/target/release/worker-bundle.json
sha256sum "$PM_WORKER_BINARY"
```

Select only schema 2 with `platform=linux`, a matching `architecture`, protocol range including 1 and the personal basic L1/SHORT runtime. Match `files.pm-worker` size and SHA-256 to the exact binary. Preserve the separate Python schema 1 directory for rollback. Neither an image reference nor a token belongs in the binary's argv template.

### Check a staged release before installation

Use a version-specific, operator-owned, read-only release root containing `linux-x86_64/pm-worker` and `linux-x86_64/worker-bundle.json` on x86-64. The selector uses Rust's local architecture name. Keep the entire tree immutable from verification through installation. Supply the Worker version and lowercase SHA-256 from an independently authenticated record. Do not take the pin from the candidate manifest. The selector does not authenticate a release signature or fetch assets.

```sh
cargo run --locked --offline --manifest-path rust/Cargo.toml -p pm-tools \
  --bin select-personal-worker -- "$RELEASE_ROOT" "$WORKER_VERSION" "$TRUSTED_SHA256"
```

The selector checks the file digest and exact schema 2 contract before executing either identity probe with an empty environment. It prints a JSON object containing `path` and `bundle` on success. Use only that path for the image context or the service executable and check the copied file against the same pin. Stop on failure. It never starts a worker, searches other architectures or falls back to a Python bundle.

## Isolated deployment

Use a dedicated environment that already enforces CPU, memory, process, storage, network and filesystem isolation. The compiler gets an empty inherited environment and anonymous input. It still runs under the Worker OS identity. Keep the pinned project immutable, do not mix trust domains and do not mount general home directories or a container socket. The [service example](../deploy/pm-worker-personal.service.example) is for an isolated VM only. Supply the [environment settings](../deploy/worker-personal.env.example), a private regular credential file and a persistent private state directory. The service uses `LoadCredential`. The binary accepts `PROOFMESH_TOKEN_FILE` or `--token-file`, never the token value on argv. Explicit `--url`, `--worker-id` and `--token-file` override their environment counterparts. Use HTTPS except for a local loopback fixture.

The operator supplies canonical absolute paths to the physical Lean bin directory, project and a separate state directory (0700). Pin the canonical Lean toolchain, SHA-256 of the exact Lake manifest and 40-digit project revision from a trusted record. The project must also have a matching `.proofmesh-revision` file. Use a separate project for each state directory. Local state must survive restart and rollback.

`--personal --once` runs one cycle. `--personal` stays active until SIGINT, SIGTERM or a fatal error. It reads the Host's self-check challenge and verifies protocol, instance, environment and the exact `Lean` import plan before compiling and reporting the measured version. The Host must accept the measurement and authorize personal dispatch. The node checks capacity and pause notices before claiming. It repeats measurements after 15 minutes or when the Host no longer confirms the previous measurement. It uses one thread, a 6963 MiB Lean budget, 16 GiB virtual address ceiling, 1 MiB output and a 180 second deadline. The watchdog cancels compilation on lost or expired leases. Templates report elaboration with placeholders separately. Unsupported jobs return an environment failure without attempting unsupported compilation.

The process reports `idle`, `paused`, `confirmed` or `already_confirmed`. Confirmation means the Host acknowledged the completion, including a negative verification. Transport interruptions and retryable statuses back off up to 60 seconds in daemon mode. The journal reserves each completion before POST. An uncertain completion blocks the next claim, including after restart. Do not delete the journal. Stop the service and reconcile the stored job hash, epoch and report hash with an authorized Host operator. Do not infer delivery from an HTTP conflict or resend an unconfirmed completion. A new process cannot automatically recover an unacknowledged report body.

## Opt-in participant drafts

Keep the personal service, schema 2 personal launch template and image defaults unchanged. For a separate externally isolated participant, select `--shared-drafts` instead of `--personal`, set `PROOFMESH_WORKER_MODE=isolated-shared-drafts` and `PROOFMESH_SHARED_SLOT_MEMORY=16g`, and provide a dedicated Worker ID and private persistent state. Do not point the 8 GiB personal service at this mode. The host and visible cgroup limits must allow at least 16 GiB. The slot uses one compiler thread, 13,926 MiB for Lean, and a 16 GiB virtual address limit. The advertised job tier stays at 8g to limit claims to small jobs. A full Mathlib import exceeded the personal 6,963 MiB compiler budget during testing.

Use an immutable, independently verified checkout of [Mathlib](https://github.com/leanprover-community/mathlib4/tree/fc4f59e577feb1a4956671bc04ac18aaaf8cd842) as the project root. The personal image does not include this project. Supply it separately with its pinned dependencies and precompiled artifacts. Lake runs Git to verify the pinned dependency checkouts even offline. The personal image lacks Git. For shared drafts, include a trusted, ABI-compatible Git executable at `/usr/bin/git` and retain the Git metadata of the eight clean dependencies. Use a dedicated build directory free of credentials, remotes with embedded tokens and user configuration. Prepare the dependency checkouts as the runtime UID and keep the final filesystem read-only. Verify the resulting image without networking before starting a Worker.

```sh
cd /project
env -i /usr/bin/git --version
printf 'import Lean\nimport Mathlib\n#check Nat.prime_two\n' | \
  env -i /opt/lean/bin/lake env /opt/lean/bin/lean -j1 -M13926 --stdin
```

Keep the compiler and device credentials isolated from other workloads. Treat this mode as experimental and use synthetic drafts until the operator has validated the isolation boundary. No team admission token, trust promotion, authoritative work, overlays, builds, or extensions are enabled.

| Setting | Required value |
| --- | --- |
| `PROOFMESH_PROJECT_REVISION` and `.proofmesh-revision` | `fc4f59e577feb1a4956671bc04ac18aaaf8cd842` |
| `PROOFMESH_LEAN_TOOLCHAIN` | `leanprover/lean4:v4.36.0` |
| `PROOFMESH_LAKE_MANIFEST_SHA256` | `11887e45895bc6c521059db7957e78e9fd7aec1884e8c931db4a42be6c1af9b5` |

The node requires `.lake/build/lib/lean/Mathlib.olean`, checks both challenges against the instance and environment, and compiles `Lean` and `Lean` plus `Mathlib` independently. Every claim needs the Host's explicit `participant_shared_drafts` response and a matching `selfcheck_confirmed`. Either local failure stops claims even if the Host still reports HEALTHY. An older Host missing the shared flag cannot trigger a claim. The Host enforces task eligibility and owner identity. Use `--personal` with its own settings for older Hosts.

## Synthetic verification

Use a disposable PG16 instance and set `PROOFMESH_DATABASE_URL` and `PROOFMESH_REQUIRE_PG_TEST=1`. Set `PM_EXECUTOR_LEAN_BIN` to the physical Lean 4.36.0 bin directory. These tests create temporary dependency-free projects. Run inside a trusted test environment with no live credentials.

```sh
cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-worker
cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-worker --test probe personal_process_registration_to_receipt -- --ignored
cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-host --bin pm-host standalone_personal_worker_real_lean -- --ignored
```

For the separate shared test, use a clean checkout at the revision above. Run `lake exe cache get Mathlib` in that checkout, verify its commit and manifest against the table and record the commit in `.proofmesh-revision`. Set `PM_WORKER_MATHLIB_PROJECT` to its absolute physical path. With the same disposable database and binary, run the following from the Engine root.

```sh
cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-host --bin pm-host standalone_shared_drafts_real_mathlib -- --ignored
```

The test expects a failed proof and a successful Mathlib proof from another member, followed by idle. Both private and authoritative jobs must have zero attempts.

For the [node image](../deploy/Dockerfile.worker-rust) use a new empty context outside the checkout. The context contains only `pm-worker`, `toolchain/bin/lean`, `toolchain/bin/lake`, `toolchain/lib/lean/` from the trusted installation and, for the fixture target, the `probe` executable reported by Cargo. The last stage contains no test binary. Keep all project data, secrets and node state outside the image.

```sh
cargo test --locked --offline --manifest-path rust/Cargo.toml -p pm-worker --test probe --no-run --message-format=json
podman build --pull=never --network=none --target fixture -f deploy/Dockerfile.worker-rust -t localhost/pm-worker:fixture "$CONTEXT"
podman run --rm --network=none --read-only --cap-drop=all --security-opt=no-new-privileges --pids-limit=128 --tmpfs /tmp:rw,nosuid,nodev,size=128m,mode=1777 localhost/pm-worker:fixture
podman build --pull=never --network=none --target participant -f deploy/Dockerfile.worker-rust -t localhost/pm-worker:personal "$CONTEXT"
podman run --rm --network=none --read-only localhost/pm-worker:personal --bundle-info
```

The offline fixture runs a loopback Rust protocol receiver and the independent Worker binary with real Lean, without Python. It checks a 503 retry with the same registration instance, one confirmed submission, SIGTERM during the next heartbeat without a second claim, a replayed claim with no second completion, a lost reply on a new epoch and refusal to claim on restart. The separate real Host test inspects PG directly.

## Compatibility and rollback

| Host | Worker | Observed on Linux x86-64, Lean 4.36.0, PG16 |
| --- | --- | --- |
| Current Rust | Native personal | Strict valid and template each DONE once. False goal FAILED once with LEAN_DIAG. Other member and authoritative jobs QUEUED, zero attempts. |
| v3.0.0 Rust | Native personal | Same five outcomes on the release schema. |
| Current Rust | v3.0.0 Python bundle | Same five outcomes on the current schema. Only synthetic samples ran under the old external-isolation option. |

Use `v3.0.0` (`ef31e318d60a1030b9af24a958aa6f0e462f28d5`) in a separate checkout with its own Cargo target directory. Build its `pm-host` and use its `scripts/build_worker.py --out` with a separate output directory. For each pair run the matching Host's `--migrate` on a fresh schema, then run it on loopback with the verifiers routes and a disposable `draft_verifier` member. Seed the five rows from the [Host fixture](../rust/crates/pm-host/src/tests/worker_http.rs). Run four one-shot starts with the same state and device. The old bundle uses `--only-own --classes SHORT --preset node --sandbox-external --no-auto-discover --once` inside the isolated lab. Compare `status`, `attempts` and `result_json` before dropping the schema. No claim is made about the production 2.14.0 deployment or other architectures.

To roll back, stop new claims, wait for completion or expiry, reconcile uncertain attempts and preserve the entire native state directory. Stop the native service before starting the previous signed bundle and its own service configuration. Confirm the old self-check and a disposable personal job before admitting regular work. Verify no completed epoch was repeated. Keep the earlier build and project pins until the rollback window closes.
