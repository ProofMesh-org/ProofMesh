# ProofMesh Rust Host Control Plane (`rust/`)

Incremental Rust rewrite of the ProofMesh Host control plane (tracking issue `#312`, Phase 0 `#313`).
Built to talk directly to the existing PostgreSQL 16 schema and adopt routes from `proofmesh/server.py`
and `proofmesh/service.py` using the Strangler Fig pattern without disturbing ongoing Python tracks.

## Physical 3-Layer Architecture

```text
pm-host  (composition root: config, pool wiring, DI, graceful shutdown)
  ├── pm-router   (Axum HTTP/MCP routes, extractors, middleware, HTTP error mapping)
  │      │        FORBIDDEN: pm-data, sqlx, tokio-postgres
  │      ▼
  ├── pm-service  (domain orchestration, auth guards, state machines)
  │      │        FORBIDDEN: pm-router, axum, tower, http, sqlx
  │      ▼
  ├── pm-data     (PostgreSQL 16 repositories, SKIP LOCKED queues, MockRepo)
  │      │        FORBIDDEN: pm-service, pm-router, axum, tower, http
  │      ▼
  └── pm-domain   (shared DTOs, domain models, DomainError — zero I/O)
```

## Verification Commands

```bash
cargo run --quiet --manifest-path rust/Cargo.toml --locked -p pm-schema-bundle | cmp - rust/crates/pm-data/src/schema_bundle.json
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers -- --self-test
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace
```

### Retired reference tools (#498)

The following five Python scripts were retired after comparing their contracts at `c60fb7cd648aa45699d112d8d853399f3cb89a3f`. Use a separate checkout at that revision for historical comparisons. The current workspace contains native gates and fixtures. The matrix builds the Worker zipapp using the Rust builder in a bounded subprocess. Executing a registered Python client still needs Python. Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test compat_matrix` to check the native build, a forbidden Worker dependency and a missing `worker_ref`.

| Historical script under `scripts/` | `pm-tools` binary | Comparison on the pinned revision |
| --- | --- | --- |
| `check_compat_matrix.py` | `check-compat-matrix` | Default report matched, exit 0. A web artifact with a bad SHA-256 sidecar produced identical failure reports, exit 1. Missing inputs stayed skipped. |
| `check_host_contract.py` | `check-host-contract` | Loopback success and seven deliberately broken fixture responses matched, including missing fields, redaction and status errors. |
| `check_rust_layers.py` | `check-rust-layers` | Exact stdout, stderr and exit status for clean, missing and forbidden dependency fixtures plus self-test. |
| `check_verifier_image.py` | `check-verifier-image` | Parsed JSON matched on the current recipe (0), missing checksum command (1) and wrong UID (1). `tests/test_worker_bundle.py::test_repo_gates_verifier_image` moved to the native CLI test `verifier_recipe_cli`. |
| `image_manifest.py` | `image-manifest` | All three files matched the golden bytes. Mutable image, duplicate probe, short session, malformed architecture digest and short revision all exited 2. |

### Layer checker contract (#498)

`check-rust-layers` reads the Cargo manifests and Rust sources directly. Run it from the checkout with the commands above. Pass `-- --rust-root PATH` to check a different workspace. Production and build dependencies, including target-specific and renamed packages, are checked. Dev dependencies, comments and source following the first `#[cfg(test)]` marker are excluded, matching the original checker.

The native CLI contract test uses a temporary workspace with a space in its name. The following results are identical for the Python reference and the Rust binary, with platform-native path separators and line endings.

| Fixture | Exit | stdout | stderr |
| --- | ---: | --- | --- |
| Clean workspace | 0 | `Rust 3-layer boundary check OK (fixture workspace)` | Empty |
| Missing workspace manifest | 1 | Empty | Names the missing manifest |
| Missing host, forbidden imports and dependencies | 1 | Empty | Lists the missing host, `axum` and `sqlx` imports, renamed `pm-data` and target build dependency `reqwest` in the router, and `pm-host` in the benchmark |
| `--self-test` | 0 | `check_rust_layers.py --self-test: OK (1 positive + 7 negative boundary checks passed)` | Empty |

Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test layers` for exact output and exit-code assertions. Set `PM_REFERENCE_ROOT` to a checkout of `c60fb7cd648aa45699d112d8d853399f3cb89a3f` and `PM_LAYER_REFERENCE_PYTHON` to a Python 3.11+ executable to run both implementations against the same fixtures. The self-test keeps the original success text for log compatibility. Invalid CLI usage exits 2, and unreadable or invalid TOML exits 1 with a diagnostic from the native parser. For rollback use the pinned historical checkout and pass the current workspace via `--rust-root`.

## Schema Migrations

For offline upgrades from a closed SQLite backup, see the [Rust import and recovery guide](tools/pm-sqlite-import/README.md).

The ordered manifest is `proofmesh/schema/sql/manifest.json`. Its UTF-8 SQL
resources supply both the embedded Rust bundle and the legacy Python readers.
`base_schema` lists the helper functions, table/index fragments, broadcasts and
triggers in execution order. Each published migration has a version, name, SQL
path and SHA-256 fingerprint over `name + NUL + sql`. Preserve its bytes,
including whitespace. Append a new migration and update the current base DDL
when changing the schema. A fresh database receives both, so migrations must be
idempotent on the current layout.

From the repository root, regenerate the committed artifact with the standalone
Rust exporter. It builds without Python, PostgreSQL or the generated artifact:

```bash
bundle=rust/crates/pm-data/src/schema_bundle.json
cargo run --quiet --manifest-path rust/Cargo.toml --locked -p pm-schema-bundle > "$bundle.new" && mv "$bundle.new" "$bundle"
```

CI compares two independent invocations byte-for-byte with each other and the
committed result. `pm-host` embeds that artifact at compile time; a deployed
binary needs only its PostgreSQL connection to migrate. Python's `ProofMeshDB`
continues to own its transaction, pool, adapters and submission recovery. Its
bootstrap and the SQLite importer read the same packaged SQL. Goldbach and
broadcast business logic, including their data queries, retain their existing
entry points. The Python migration executor still verifies recorded checksums
and handles legacy adoption. The Rust migration executor remains in `pm-data`.

The [PostgreSQL 16 compatibility matrix](../docs/pg-migration-evidence.md) records the
release checks, cancellation, concurrent startup and schema backup restore.

Normal `pm-host` startup **does not** run migrations. Apply them explicitly
before switching a deployment to the new binary:

```bash
pm-host --migrate          # or: pm-host migrate
```

The migration command reads `PROOFMESH_DATABASE_URL` (falling back to
`DATABASE_URL`) plus the PostgreSQL pool variables below. It bootstraps an
empty schema directly to the current shape, applies missing ordered migrations,
adopts legacy rows that predate checksums, and is a no-op when everything is
already recorded. The whole run is one transaction under the same
`schema_migrations` advisory lock as the Python Host, so concurrent migrators
serialize.

| Exit code | Meaning |
|---|---|
| `0` | Migrations applied or already up to date (no-op) |
| `2` | Migration drift: an applied migration was edited or renamed |
| `3` | Database connection failure |
| `1` | Any other SQL or configuration error |

## Running the Host

```bash
PROOFMESH_DATABASE_URL=postgresql:///proofmesh \
PROOFMESH_RUST_HOST_TOKEN=host-key \
cargo run --manifest-path rust/Cargo.toml -p pm-host
```

The host serves the routes listed in `PROOFMESH_RUST_ROUTES` (default: all six
Phase 1 read routes). Unmatched requests usually return `404 route_not_taken_over`
unless `PROOFMESH_FALLBACK_UPSTREAM` names a loopback Host to proxy to. That
variable is optional: this repository no longer ships the Python Host, so there
is no default upstream. The deployment templates fix the listener at
`127.0.0.1:8788` (`deploy/pm-host.env.example`, matched by
`deploy/Caddyfile.example`); the bare-cargo default below stays `8787` so a
local run cannot collide with a deployed instance.

The [project pilot](../docs/PROJECT_WORKBENCHES.md) requires the `projects`
route group. The Host always reserves `/api/v4/projects` and its subpaths.
When disabled, they return `404 project_route_not_found` locally, even if a
fallback upstream is configured.

| Variable | Default | Meaning |
|---|---|---|
| `PROOFMESH_RUST_BIND` | `127.0.0.1:8787` | Listen address (loopback unless `PROOFMESH_RUST_ALLOW_PUBLIC_BIND=1`); `deploy/pm-host.env.example` pins `127.0.0.1:8788` to match the Caddy template |
| `PROOFMESH_DATABASE_URL` | — | PostgreSQL 16 DSN; startup fails without it unless `PROOFMESH_RUST_ALLOW_UNWIRED=1` |
| `PROOFMESH_FALLBACK_UPSTREAM` | — | Optional loopback Host base URL for requests no route group takes over (loopback unless `PROOFMESH_RUST_ALLOW_REMOTE_UPSTREAM=1`); unset answers `404 route_not_taken_over` |
| `PROOFMESH_RUST_ROUTES` | all six | Comma-separated route groups. Unset enables only `health,runtime,live,tiers,notices,tasks`. Optional groups include `metrics,verifiers,mcp,planner,projects`. Use `none` to disable all selectable groups. Legacy alias `PROOFMESH_RUST_TAKEOVER` |
| `PROOFMESH_RUST_TIMEOUT_SECS` | `30` | Deadline for the Rust-native read routes |
| `PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS` | `300` | Deadline for requests forwarded to the Python Host; `0` removes it |
| `PROOFMESH_RUST_HOST_TOKEN` / `PROOFMESH_TOKEN` | — | Host token (planner); `PROOFMESH_TOKEN` is the Python Host's `--token` default |
| `PROOFMESH_RUST_MEMBER_TOKENS` | — | Member credentials: `member_id:token:role[,role];...` (a token may contain `:`) |
| `PROOFMESH_TOKENS` / `PROOFMESH_TOKENS_FILE` | — | Python-shaped JSON roster (`{"secret": {"member_id": .., "role": ..}}`), read when `PROOFMESH_RUST_MEMBER_TOKENS` is unset |
| `PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS` | `2` | Anonymous `/api/cluster/live` snapshot cache in seconds, `0` disables it (max 3600) |
| `PROOFMESH_RUST_L1_SANDBOX` | `remote` | Reported by `/api/health`: `auto`, `docker`, `bwrap`, `none` or `remote` |
| `PROOFMESH_RUST_UNSAFE_HOST_L1` | `false` | Reported by `/api/health` |
| `PROOFMESH_RUST_TIER_OVERRIDES` | — | `pattern=tier;...` with canonical keys and tiers `S/A/B/C` |
| `PROOFMESH_RUST_MEMBER_TIER_OVERRIDES` | — | `member:pattern=tier\|pattern=tier;...` with exact model names |
| `PROOFMESH_RUST_PUBLIC_DASHBOARD` | `true` | Public dashboard; `false` makes `/api/runtime`, `/api/cluster/live`, `/api/models/tiers` and `/api/site-notices` require credentials. `/api/health` always requires credentials |
| `PROOFMESH_RUST_GITHUB_LOGIN` | `false` | Reported by `/api/runtime`; enables GitHub sign-in and makes static tokens optional |
| `PROOFMESH_RUST_GITHUB_ENFORCED` | `false` | Enforce the legacy-login allow-list for static and database tokens; GitHub sessions are exempt |
| `PROOFMESH_RUST_RECLAIM_INTERVAL_SECS` | `5` | Sweep expired leases on a timer. Queue notifications only wake waiting claim requests. |
| `PROOFMESH_RUST_QUEUE_POLL_MS` | `1000` | Fallback wake interval while LISTEN is active. With a single pool connection the Host skips LISTEN and uses timed claim polling. |
| `PROOFMESH_RUST_PG_SCHEMA` / `PROOFMESH_RUST_PG_MAX_CONNECTIONS` / `PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS` | — / `8` / — | PostgreSQL pool tuning; `0` keeps the server default statement timeout |
| `PROOFMESH_RUST_METACOGNITION` / `PROOFMESH_RUST_CLIENT_ARTIFACTS` | `false` | Reported by `/api/runtime` |

A deployment whose `PROOFMESH_DATABASE_URL` is set needs no static credential: member tokens and GitHub sessions enrolled in PostgreSQL authenticate normally. `PROOFMESH_RUST_ALLOW_UNWIRED=1` without a database still requires one static source.

Forwarded requests keep a 300 s router deadline by default so a hung upstream cannot hold a connection forever; raise `PROOFMESH_RUST_FALLBACK_TIMEOUT_SECS` (or set it to `0`) if `/mcp` compiles routinely take longer.

If the Host shares an environment file with a Worker, keep the Worker's `PROOFMESH_TOKEN` out of the Host's environment: the Host reads that variable as a planner host token.

### Verifier image hand-off

Run `cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin image-manifest -- --help` from the repository root. Pass `--out-dir`, `--lean-toolchain`, `--lake-manifest-sha256`, `--project-revision`, `--l1` and at least one `--probe name=Module`. The legacy `--goldbach-commit` spelling remains accepted. Only immutable image references are accepted. The output directory receives `runtime.json`, `admission-policy.json` and `summary.md`.

`cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test image_manifest` exercises the CLI twice against the three files generated by `scripts/image_manifest.py` at `f239ef34` using `tools/pm-tools/tests/fixtures/manifest/args.json`. Both runs must match those bytes with LF line endings. Standard output is compact JSON with the same paths, digests and baseline ID. Validation errors use exit status 2 and a single diagnostic on stderr. The test covers mutable references, repeated probes, short sessions, invalid architectures and short revisions. No registry credentials are needed.

### Verify the image recipe

From the repository root run `cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-verifier-image -- deploy/Dockerfile.verifier --json`. The ten checks use the Dockerfile text and need no Docker daemon. Exit codes are 0 for a passing recipe, 1 for failed checks and 2 for unreadable input or invalid arguments. The default path is relative to the repository root. The JSON output uses compact formatting. Human-readable output and parsed JSON match the Python reference on the current recipe and fixtures with a missing checksum command or wrong user. Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools` to exercise all ten negative cases and the layer checks.

### Host contract check

Run `cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-host-contract -- --base-url http://127.0.0.1:8000` with `PROOFMESH_CONTRACT_MEMBER_TOKEN` and `PROOFMESH_CONTRACT_VERIFIER_TOKEN` set to distinct fixture credentials. The synchronous library API is `pm_tools::host_contract::check_host_contract(base, member, verifier)`. Invalid URLs or missing credentials fail before network access.

Use `--task-id ID` (or `PROOFMESH_CONTRACT_TASK_ID`) to require the fixture task on both public and member views. Success writes `PASS ProofMesh Host contract (6 endpoints)` to stdout and exits 0. Contract failures write `FAIL` and the failing check to stderr and exit 1. CLI usage errors exit 2. Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test host_contract` to exercise the loopback fixture. Set `PM_REFERENCE_ROOT` to the pinned historical checkout above and `PM_HOST_REFERENCE_PYTHON` to a Python executable to check the same requests and expected results against the Python reference.

### Deployment parity (#499)

From the repository root run `CADDY_BIN=/absolute/path/to/caddy cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test deployment -- --include-ignored`. Linux CI verifies the pinned Caddy 2.11.9 archive checksum before running this command. The eight static checks run without a binary. Two adaptation checks and the Linux metrics HTTP test require Caddy and are ignored unless explicitly selected. Missing Caddy causes the explicit run to fail.

At `0aeed03`, running `python -m pytest -q tests/test_deploy_topology.py tests/test_deploy_templates.py` with the same `CADDY_BIN` produced 11 passes, exit 0. The Rust replacement produced 11 passes, exit 0. The topology file maps to seven static listener, service, route and documentation checks plus the default and overridden Caddy dial checks. The template file maps to `templates_are_sqlite_free` and `public_metrics_denied`. The HTTP test requires a 403 or 404 when both upstream sockets are absent, so proxying the request and returning 502 fails. Only the child Caddy process is stopped at teardown.

### Offline Worker and Host protocol check (#499, #502)

On Linux with Bash, jq, rootless Podman, cached Cargo dependencies and a local PostgreSQL 16 image compatible with the build machine's libc, run from the repository root

```sh
rust/tools/verify-worker-offline.sh docker.io/library/postgres:16
```

The script prints the local image digest and architecture. It builds the test executable offline and copies it into a disposable container with a read-only root filesystem, no external network and a fresh PostgreSQL cluster in tmpfs. It rejects `python` or `python3` on the container PATH and requires both named tests to pass. No host database configuration or source checkout is mounted.

The paginated inventory test covers 16,385 modules and self-check recovery. The receipt test uses the Rust Worker state machines and the Host's in-process HTTP router. It checks that a personal claim leaves another member's job queued, that a simulated Lean diagnostic is stored as `FAILED`, and that acknowledging the same response twice does not permit a second completion. The fixture supplies synthetic check results. It does not launch Lean or a standalone Worker daemon.

For the separate TCP transport test, configure an isolated test PostgreSQL 16 database and run `PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-host --bin pm-host rust_worker_http_roundtrip`. This check requires loopback HTTP connectivity in the test environment.
