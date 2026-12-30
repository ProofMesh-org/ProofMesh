# ProofMesh Rust Host Control Plane (`rust/`)

Pure Rust implementation of the ProofMesh Host control plane (`pm-host`, tracking `#312`).
Python's `server.py` / `service.py` control plane has been retired (`#387`), leaving `pm-host`
as the single control plane talking directly to the PostgreSQL 16 schema.

## Physical 3-Layer Architecture

```text
pm-host  (composition root: config, pool wiring, DI, graceful shutdown)
  ├── pm-router   (Axum HTTP/MCP routes, extractors, middleware, HTTP error mapping)
  │      │        FORBIDDEN: pm-data, sqlx, tokio-postgres
  │      ▼
  ├── pm-service  (domain orchestration, auth guards, state machines)
  │      │        FORBIDDEN: pm-router, axum, tower, http, sqlx
  │      ▼
  ├── pm-data     (PostgreSQL 16 repositories, SKIP LOCKED queues)
  │      │        FORBIDDEN: pm-service, pm-router, axum, tower, http
  │      ▼
  └── pm-domain   (shared DTOs, domain models, DomainError — zero I/O)
```

## Verification Commands

```bash
cargo run --quiet --manifest-path rust/Cargo.toml --locked -p pm-schema-bundle > /dev/null
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers
cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers -- --self-test
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace
```

### Retired reference tools (#498)

The following five Python scripts were retired after comparing their contracts at `c60fb7cd648aa45699d112d8d853399f3cb89a3f`. Use a separate checkout at that revision for historical comparisons. The current workspace contains native gates and fixtures.

| Historical script under `scripts/` | `pm-tools` binary | Comparison on the pinned revision |
| --- | --- | --- |
| `check_compat_matrix.py` | *(retired in #1011)* | Previously ported to Rust and compared at `c60fb7cd`; retired in #1011 after Python Host (#387) and Fallback proxy (#967) removal. |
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
| `--self-test` | 0 | `check_rust_layers.py --self-test: OK (3 positive + 10 negative boundary checks passed)` | Empty |

Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test layers` for exact output and exit-code assertions. Set `PM_REFERENCE_ROOT` to a checkout of `c60fb7cd648aa45699d112d8d853399f3cb89a3f` and `PM_LAYER_REFERENCE_PYTHON` to a Python 3.11+ executable to run both implementations against the same fixtures. The self-test keeps the original success text for log compatibility. Invalid CLI usage exits 2, and unreadable or invalid TOML exits 1 with a diagnostic from the native parser. For rollback use the pinned historical checkout and pass the current workspace via `--rust-root`.

## Schema Migrations

The one-off Rust SQLite offline import tool has been retired (#1015); historical code and recovery docs are archived at tag `v3.3.0` and branch `725-dev`.

The base DDL header is `proofmesh/schema/sql/manifest.json`, and ordered
migrations are auto-discovered at compile time from
`proofmesh/schema/sql/migrations/<version>-<name>.sql` by `pm-data/build.rs`
(via `pm-schema-bundle`).
`base_schema` lists the helper functions, table/index fragments, broadcasts and
triggers in execution order. Each migration filename supplies its positive `i32`
version and lowercase kebab-case name, with its SHA-256 fingerprint computed over
`name + NUL + sql`. Published migrations (`0001..0047`) are frozen byte-for-byte.
Add a single new `.sql` file under `proofmesh/schema/sql/migrations/` (prefer
`YYMMDDNN-<name>.sql`, e.g. `26122801-example.sql`, to avoid concurrent PR
version collisions) and update the current base DDL when changing the schema —
no JSON manifest or bundle edits are needed. A fresh database receives both, so
migrations must be idempotent on the current layout.

To inspect the generated embedded bundle or the full release manifest locally
(without Python or PostgreSQL):

```bash
cargo run --quiet --manifest-path rust/Cargo.toml --locked -p pm-schema-bundle > /tmp/schema_bundle.json
cargo run --quiet --manifest-path rust/Cargo.toml --locked -p pm-schema-bundle -- --manifest > /tmp/manifest.json
```

`pm-host` embeds the generated bundle directly from `$OUT_DIR` at compile time;
a deployed binary needs only its PostgreSQL connection to migrate via `pm-data`'s
embedded SQL migration executor.

See [NATIVE_PG_TESTS.md](../docs/NATIVE_PG_TESTS.md) for the active PostgreSQL 16
native regression suite (`scripts/run_native_pg_tests.sh`), including schema
migrations, idempotency, drift detection, concurrency lock, and append-only score
trigger checks.

Normal `pm-host` startup **does not** run migrations. Apply them explicitly
before switching a deployment to the new binary:

```bash
pm-host --migrate          # or: pm-host migrate
```

The migration command reads `PROOFMESH_DATABASE_URL` (falling back to
`DATABASE_URL`) plus the PostgreSQL pool variables below. It bootstraps an
empty schema directly to the current shape, applies missing ordered migrations,
adopts legacy rows that predate checksums, and is a no-op when everything is
already recorded. A schema-scoped advisory lock serializes the full operation.
Use a direct or session-pooled connection. Bootstrap, preflight, and migration
retry the session lock outside a transaction. This lets index validation finish
even when it must wait for a competing lock probe's virtual transaction.
Preflight starts its read-only transaction after obtaining the shared lock.
All ledger writes and ordinary DDL
share a transaction. An online index build can survive a failed transaction.

[Migration 0043](../proofmesh/schema/sql/migrations/0043-leased-owner-index.sql)
narrows instance, member quota and active lease reads to a candidate owner key
within leased nodes. Exact ID and literal prefix checks still decide ownership.
The separate node ID index keeps the reclaimer's order. The new index omits
expiry timestamps so a renewal can still use HOT when page space permits.
On a verified 0042 schema, the candidate `pm-host --prepare-lease-index`
can run before the [approved migration window](../docs/host-rollback.md).
It uses `CREATE INDEX CONCURRENTLY` and leaves the ledger at 0042. Run
`--migrate` in the window to reuse the index and record 0043. Without
preparation the 0042 upgrade builds it concurrently during that window.
A retry can recover an interrupted matching build. A conflicting definition
is drift. The candidate `--check-migrations` verifies the ledger and index.
After 0043 is recorded an older 0042 checker will return exit code 2.
Fresh installs and older upgrades still use transactional DDL.

[Migration 0042](../proofmesh/schema/sql/migrations/0042-claim-parent-indexes.sql)
builds parent lookup indexes on `nodes` and `node_edges` to check direct claims
across legacy task boundaries. Each regular `CREATE INDEX` holds a `SHARE` lock
on its table until the migration transaction commits or rolls back. Plan a
[write pause](../docs/host-rollback.md) for both tables, including lease renewals,
and measure build time, extra disk space and WAL on a representative copy.
The existing task-first indexes still support task scans, edge uniqueness and
reverse lookups.

| Exit code | Meaning |
|---|---|
| `0` | Migrations applied or already up to date (no-op) |
| `2` | Migration drift, including a missing baseline in a non-empty schema or an edited or renamed migration |
| `3` | Database connection failure |
| `1` | Any other SQL or configuration error |

## Running the Host

```bash
PROOFMESH_DATABASE_URL=postgresql:///proofmesh \
PROOFMESH_RUST_HOST_TOKEN=host-key \
cargo run --manifest-path rust/Cargo.toml -p pm-host
```

The host serves the capability route groups listed in `PROOFMESH_CAPABILITIES`
(default when unset: `core-read`, the six read-only core routes; `deploy/pm-host.env.example`
sets `PROOFMESH_CAPABILITIES=core` for the standard 9-group `RouteGroup::STANDARD_CORE` control plane).
Unmatched or disabled requests return `404 route_not_taken_over` (or
`404 project_route_not_found` under `/api/v4/projects`). Legacy
`PROOFMESH_RUST_ROUTES` and `PROOFMESH_RUST_TAKEOVER` remain accepted during
migration with a startup deprecation warning. See the full inventory and
migration guide in [HOST_CONFIG_REFERENCE.md](../docs/HOST_CONFIG_REFERENCE.md).
The deployment templates fix the listener at `127.0.0.1:8788`
(`deploy/pm-host.env.example`, matched by `deploy/Caddyfile.example`); the
bare-cargo default below stays `8787` so a local run cannot collide with a
deployed instance.

The [project pilot](../docs/PROJECT_WORKBENCHES.md) requires the `projects`
capability. The Host always reserves `/api/v4/projects` and its subpaths.
When disabled, they return `404 project_route_not_found` locally.

| Variable | Default | Meaning |
|---|---|---|
| `PROOFMESH_RUST_BIND` | `127.0.0.1:8787` | Listen address (loopback unless `PROOFMESH_RUST_ALLOW_PUBLIC_BIND=1`); `deploy/pm-host.env.example` pins `127.0.0.1:8788` to match the Caddy template |
| `PROOFMESH_DATABASE_URL` | — | PostgreSQL 16 DSN; startup fails without it unless `PROOFMESH_RUST_ALLOW_UNWIRED=1` |
| `PROOFMESH_CAPABILITIES` | `core-read` (6 read routes) | Comma-separated capability bundles (`core`, `core-read`, `none`) and individual route groups (`projects`, `admin-control`, `agents`, etc.; retired tokens such as `patrol`, `verifiers`, `invites`, `github-device`, `goldbach-ops`, `sync-health`, `reflux-congestion`, `task-breaker` are ignored with a warning). Legacy aliases `PROOFMESH_RUST_ROUTES` and `PROOFMESH_RUST_TAKEOVER` emit a deprecation warning |
| `PROOFMESH_RUST_TIMEOUT_SECS` | `30` | Deadline for HTTP requests |
| `PROOFMESH_RUST_HOST_TOKEN` / `PROOFMESH_TOKEN` | — | Host token (planner); `PROOFMESH_TOKEN` is the Python Host's `--token` default |
| `PROOFMESH_RUST_MEMBER_TOKENS` | — | Member credentials: `member_id:token:role[,role];...` (a token may contain `:`) |
| `PROOFMESH_TOKENS` / `PROOFMESH_TOKENS_FILE` | — | Python-shaped JSON roster (`{"secret": {"member_id": .., "role": ..}}`), read when `PROOFMESH_RUST_MEMBER_TOKENS` is unset |
| `PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS` | `2` | Anonymous `/api/cluster/live` and `/api/leaderboard` snapshot cache in seconds, `0` disables it (max 3600; uses bounded SWR when `> 0`) |
| `PROOFMESH_RUST_PRIVATE_LIVE_CACHE_SECS` | `min(public, 2)` | Authenticated `/api/cluster/live` privacy-partitioned cache in seconds, `0` uses zero-staleness singleflight only (max 3600; uses bounded SWR when `> 0`) |
| `PROOFMESH_RUST_L1_SANDBOX` | `remote` | Reported by `/api/health`: `auto`, `docker`, `bwrap`, `none` or `remote` |
| `PROOFMESH_RUST_UNSAFE_HOST_L1` | `false` | Reported by `/api/health` |
| `PROOFMESH_RUST_TIER_OVERRIDES` | — | `pattern=tier;...` with canonical keys and tiers `S/A/B/C` |
| `PROOFMESH_RUST_MEMBER_TIER_OVERRIDES` | — | `member:pattern=tier\|pattern=tier;...` with exact model names |
| `PROOFMESH_RUST_PUBLIC_DASHBOARD` | `true` | Public dashboard; `false` makes `/api/runtime`, `/api/cluster/live`, `/api/models/tiers` and `/api/site-notices` require credentials. `/api/health` always requires credentials |
| `PROOFMESH_RUST_GITHUB_LOGIN` | `false` | Reported by `/api/runtime`; enables GitHub sign-in and makes static tokens optional |
| `PROOFMESH_RUST_RECLAIM_INTERVAL_SECS` | `5` | Sweep expired node leases on a timer |
| `PROOFMESH_RUST_PG_SCHEMA` / `PROOFMESH_RUST_PG_MAX_CONNECTIONS` / `PROOFMESH_RUST_PG_READ_MAX_CONNECTIONS` / `PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS` | — / `8` / — / — | PostgreSQL pool tuning; `PROOFMESH_RUST_PG_READ_MAX_CONNECTIONS=1..=64` creates a dedicated read pool, while unset, empty or `0` shares the primary pool. `0` keeps the server default statement timeout |
| `PROOFMESH_RUST_METACOGNITION` / `PROOFMESH_RUST_CLIENT_ARTIFACTS` | `false` | Reported by `/api/runtime` (`PROOFMESH_RUST_CLIENT_ARTIFACTS` is a boolean flag) |

A deployment whose `PROOFMESH_DATABASE_URL` is set needs no static credential: member tokens and GitHub sessions enrolled in PostgreSQL authenticate normally. `PROOFMESH_RUST_ALLOW_UNWIRED=1` without a database still requires one static source.

For the full 64-variable inventory (core startup, operations/traffic/archive, and legacy compatibility aliases), see [docs/HOST_CONFIG_REFERENCE.md](../docs/HOST_CONFIG_REFERENCE.md).

If the Host shares an environment file with a Worker, keep the Worker's `PROOFMESH_TOKEN` out of the Host's environment: the Host reads that variable as a planner host token.

### Verifier image hand-off

Run `cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin image-manifest -- --help` from the repository root. Pass `--out-dir`, `--lean-toolchain`, `--lake-manifest-sha256`, `--project-revision`, `--l1` and at least one `--probe name=Module`. The legacy `--goldbach-commit` spelling remains accepted. Only immutable image references are accepted. The output directory receives `runtime.json`, `admission-policy.json` and `summary.md`.

### Verify the image recipe

From the repository root run `cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-verifier-image -- deploy/Dockerfile.verifier --json`. The ten checks use the Dockerfile text and need no Docker daemon. Exit codes are 0 for a passing recipe, 1 for failed checks and 2 for unreadable input or invalid arguments. The default path is relative to the repository root. The JSON output uses compact formatting. Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test verifier_recipe_cli` (or `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools`) to exercise the recipe CLI, layer checks, and negative cases.

### Host contract check

Run `cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-host-contract -- --base-url http://127.0.0.1:8000` with `PROOFMESH_CONTRACT_MEMBER_TOKEN` and `PROOFMESH_CONTRACT_VERIFIER_TOKEN` set to distinct fixture credentials. The synchronous library API is `pm_tools::host_contract::check_host_contract(base, member, verifier)`. Invalid URLs or missing credentials fail before network access.

Use `--task-id ID` (or `PROOFMESH_CONTRACT_TASK_ID`) to require the fixture task on both public and member views. Success writes `PASS ProofMesh Host contract (6 endpoints)` to stdout and exits 0. Contract failures write `FAIL` and the failing check to stderr and exit 1. CLI usage errors exit 2.

### Deployment parity (#499)

From the repository root run `CADDY_BIN=/absolute/path/to/caddy cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test deployment -- --include-ignored`. Linux CI verifies the pinned Caddy 2.11.9 archive checksum before running this command. The static checks run without a binary. Three adaptation checks and three Linux HTTP tests require Caddy and are ignored unless explicitly selected. Missing Caddy causes the explicit run to fail.

### Active `pm-tools` & Native PG16 Suites

Key integration and gate test suites in `pm-tools` and `pm-data`:

```bash
cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test deployment
cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test layers
cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test verifier_recipe_cli
cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test release_smoke
cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test python_residual
```

To run the Python-free PostgreSQL 16 regression suite inside a disposable container, see [NATIVE_PG_TESTS.md](../docs/NATIVE_PG_TESTS.md) and run `bash scripts/run_native_pg_tests.sh`.
