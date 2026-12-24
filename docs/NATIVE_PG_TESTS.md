# Native PG16 regression gate

The [Rust workflow](../.github/workflows/ci-rust.yml) builds on the Linux runner and runs [scripts/run_native_pg_tests.sh](../scripts/run_native_pg_tests.sh) against a disposable PostgreSQL 16 service. The script stages only the compiled Rust binaries (`pm-host`, `native-host-smoke`, `check-native-suite`, and the core PG16 integration test executables) into a read-only mount inside a non-root Debian container with `python` and `python3` verified absent.

From the repository root, use a temporary PG16 server with schema creation rights, Docker (or `CONTAINER_RUNTIME=podman`), and `jq`. Set `PG_CONTAINER_ID` to that server's container ID and `PROOFMESH_DATABASE_URL` to its **in-container loopback** URL on port 5432, then run `bash scripts/run_native_pg_tests.sh`.

## Selected native PG16 suites

The [Rust runner](../rust/tools/pm-tools/src/bin/check-native-suite.rs) executes each selected test binary serially (`--test-threads=1`) inside the Python-free container. A missing binary, nonzero exit, malformed summary, ignored test, or pass count below the group floor fails the run.

| Binary | Crate | Coverage |
| --- | --- | --- |
| `native-host-smoke` + `pm-host` | `pm-tools` / `pm-host` | `--migrate` plus loopback HTTP `/api/runtime`, `/api/health`, and retired-route 404 smoke. |
| [`pg_migration_integration`](../rust/crates/pm-data/tests/pg_migration_integration.rs) | `pm-data` | Embedded schema migrations, idempotency, drift detection, concurrency lock, and append-only score trigger sanity. |
| [`pg_integration`](../rust/crates/pm-data/tests/pg_integration.rs) | `pm-data` | Core PostgreSQL repository reads, read-only sessions, and schema error handling. |
| [`pg_projects`](../rust/crates/pm-data/tests/pg_projects.rs) | `pm-data` | `/api/v4/projects` repository CRUD, work/deliveries, review, knowledge, and multi-source fan-out. |
| [`pg_account_admin_integration`](../rust/crates/pm-data/tests/pg_account_admin_integration.rs) | `pm-data` | Member accounts, `pmt_` PATs, roles, notices, and admin control lock order. |
| [`pg_queue_integration`](../rust/crates/pm-data/tests/pg_queue_integration.rs) | `pm-data` | Lease reclaimer leadership and expiry handling. |
| [`pg_account`](../rust/crates/pm-service/tests/pg_account.rs) | `pm-service` | GitHub account service, `pmt_` PAT lifecycle, prover instances, and 3-tier RBAC. |
| [`pg_account_web`](../rust/crates/pm-service/tests/pg_account_web.rs) | `pm-service` | Browser GitHub OAuth and web session flows. |
| [`pg_admin_retry_recovery`](../rust/crates/pm-service/tests/pg_admin_retry_recovery.rs) | `pm-service` | Admin recovery after a verifier environment failure, lease fencing and original-author settlement. |

Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-native-suite` for the runner's unit tests.

## Retired transition harness (#1043)

The historical `#499` pytest baseline lock (`docs/499-baseline.tsv`, `legacy_inventory.rs`) and dual-stack Python/SQLite parity suites (`live_parity`, `pg_trigger_convergence`, `common/migration_parity`, `archive_inspect`, etc.) were retired in `#1043` after the Python Host/Worker runtime was fully removed.
