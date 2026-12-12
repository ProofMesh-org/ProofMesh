# Python callers during the Rust tool transition (#498 / #499)

## Active tool entry points

Linux and Windows CI, staging packaging and the participant-v1 image build now use `cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin build-worker -- --out DIR`. The compatibility matrix invokes the same implementation in a bounded subprocess with contract credentials removed. A registered Client zipapp still needs Python for its version probe. The participant-v1 smoke job builds `release-smoke` before exposing the verifier credential and passes the environment variable name to the executable. It checks the same pinned digest before promotion. No image tag or promotion policy changes.

The separately gated participant-v3 workflow still uses the reference packager and Python end-to-end harness. Historical rollback drills retain their checkout-specific commands. The Rust packager writes a stored ZIP with a new digest and size. Deploy the generated sidecar and manifest together with the new archive. For rollback, restore the corresponding workflow step and all three assets from the same previous revision. Avoid mixing artifacts from different builders.

## Historical caller inventory

At `4b2c6b693905`, **five Python tools remain in `scripts/`**. Four workflows make eight direct calls to three Engine tools. The two offline tools still have Python test callers and documented operator uses. Staging uses Python to check the packaged Worker's version and Rust to migrate the database.

This map covers tracked files in the Engine checkout. Links point to call sites, tests or instructions at the inspected revision. Workflow definitions show what a job would run. They do not establish which releases or services are live. [The #493 inventory](493-python-inventory.md) describes an earlier tree.

| Tool | Workflow or operator use | Regression evidence |
| --- | --- | --- |
| [`scripts/build_worker.py`](../scripts/build_worker.py#L143) | Five workflow steps plus the Rust compatibility matrix build the Worker. | [`tests/test_worker_bundle.py`](../tests/test_worker_bundle.py#L26) loads the builder by path, launches it and runs the zipapp with `--version` and `--help`. It also checks [runtime metadata and tier validation](../tests/test_worker_bundle.py#L65) and [argument generation](../tests/test_worker_bundle.py#L504). |
| [`scripts/release_smoke.py`](../scripts/release_smoke.py#L190) | [`participant-image.yml` → `smoke`](../.github/workflows/participant-image.yml#L231) checks the pinned image before promotion. | [`tests/test_release_smoke.py`](../tests/test_release_smoke.py#L14) loads the script by path and checks input validation, reports and error handling. [`tests/test_worker_probe_host.py`](../tests/test_worker_probe_host.py#L94) tests the [Worker probe](../proofmesh/worker.py#L1470) separately. |
| [`scripts/e2e_participant.py`](../scripts/e2e_participant.py#L114) | [`participant-v3.yml` → `test`](../.github/workflows/participant-v3.yml#L69) runs the end-to-end test itself. | [`tests/test_participant_compose.py`](../tests/test_participant_compose.py#L6) checks Compose, readiness and release conditions statically. It never launches the harness. |
| [`scripts/checkpoint_inspector.py`](../scripts/checkpoint_inspector.py#L693) | [Offline investigation](OFFLINE_ARCHIVE_INVESTIGATION.md#L33) and fixture generation instructions. No workflow step invokes it. | [`tests/test_checkpoint_log.py`](../tests/test_checkpoint_log.py#L26) loads it by path. The [cross-service test](../tests/test_checkpoint_log.py#L183) calls `inspect_checkpoint_files` and `main`, checking broken hops, state flaps, findings and exit 2. |
| [`scripts/migrate_sqlite_to_pg.py`](../scripts/migrate_sqlite_to_pg.py#L2111) | [Operator import and verification](OPERATIONS_AND_DEPLOYMENT.md#L593). The references in [`ci-rust.yml` push](../.github/workflows/ci-rust.yml#L10) and [pull request](../.github/workflows/ci-rust.yml#L23) are path filters only. | [`tests/test_sqlite_to_pg_migration.py`](../tests/test_sqlite_to_pg_migration.py#L9) imports the module and calls `run_migration` with the [`pg_db` fixture](../tests/conftest.py#L11). |

## Worker packaging

[The Rust builder](../rust/tools/pm-tools/src/bin/build-worker.rs) now exists alongside the original entry point. Its [comparison test](../rust/tools/pm-tools/tests/build_worker.rs) executes both builders and checks member equivalence. The uncompressed Rust package changes size and digest. Both packages still run a Python Worker.

[`build_worker.py`](../scripts/build_worker.py#L153) checks the Worker import closure for Host modules and third-party imports, reads [the Worker version and protocol](../proofmesh/worker_version.py), and [writes](../scripts/build_worker.py#L181) `worker.pyz`, `worker.pyz.sha256` and `worker-bundle.json`. The [generated `__main__.py`](../scripts/build_worker.py#L108) calls `proofmesh.worker.main`. The archive uses the Python standard library. Collecting [`test_worker_bundle.py`](../tests/test_worker_bundle.py#L17) also imports [Goldbach sync](../proofmesh/goldbach_sync.py#L51), which loads [`psycopg`](../proofmesh/pg.py#L15).

| Builder caller | What consumes the output |
| --- | --- |
| [`ci.yml` → `verify`](../.github/workflows/ci.yml#L51) and [`verify-windows`](../.github/workflows/ci.yml#L104) | Both build into runner temporary storage as a packaging check. |
| [`deploy-staging.yml` → `build`](../.github/workflows/deploy-staging.yml#L98) | The staging archive includes the static `pm-host`, Worker files and a separate copy of `proofmesh/`. |
| [`participant-image.yml` → `build`](../.github/workflows/participant-image.yml#L98) | On a push, the build passes the output as the `worker_bundle` context to the `participant` target of [`deploy/Dockerfile.verifier`](../deploy/Dockerfile.verifier#L34). |
| [`participant-v3.yml` → `test`](../.github/workflows/participant-v3.yml#L66) | Both architectures build [`deploy/verifier/Dockerfile`](../deploy/verifier/Dockerfile#L3) from the output directory. The [publish job](../.github/workflows/participant-v3.yml#L144) reuses the `tested-worker` zipapp [uploaded by the x64 runner](../.github/workflows/participant-v3.yml#L89). |
| [`check-compat-matrix` → `worker()`](../rust/tools/pm-tools/src/bin/check-compat-matrix.rs#L155) | The [tracked manifest](compat-manifest.json#L15) sets `worker_build` to `true`. The Rust CLI [runs the builder](../rust/tools/pm-tools/src/bin/check-compat-matrix.rs#L164), then checks the ZIP and available checksum. Other rows can set `worker_build` to `false` to inspect an existing artifact. A [registered client `.pyz`](../rust/tools/pm-tools/src/bin/check-compat-matrix.rs#L124) independently runs under Python with `-I` and `--version`. |

The [quickstart](../README.md#L48) uses the Rust builder. Python build instructions appear in the [PR checklist](../.github/pull_request_template.md#L18), [architecture guide](ARCHITECTURE.md#L284), [onboarding](MEMBER_ONBOARDING.md#L17), [operations guide](OPERATIONS_AND_DEPLOYMENT.md#L267) and [image release guide](IMAGE_RELEASE.md#L515). The last shows how `image-manifest` output reaches the builder via `--runtime-json`.

## Deployment and release checks

- **Staging** — [`deploy/proofmesh-host-deploy.sh`](../deploy/proofmesh-host-deploy.sh#L48) requires all three Worker files and verifies the binary and zipapp digests. It [checks the staged archive](../deploy/proofmesh-host-deploy.sh#L76) with the virtual environment's Python using `-I` and `--version`, runs `pm-host --migrate`, then [installs the artifacts](../deploy/proofmesh-host-deploy.sh#L89). Only after Host health checks pass does it [switch the Worker symlink](../deploy/proofmesh-host-deploy.sh#L140). The receiver never runs the builder or Python `db-init`.
- **Image promotion** — The [manual smoke job](../.github/workflows/participant-image.yml#L179) verifies the candidate digest. The [Python driver](../scripts/release_smoke.py#L212) checks Host health and runs the image's `--probe-host` for heartbeat, admission and claim. [`promote` depends on `smoke`](../.github/workflows/participant-image.yml#L236). The [operator instructions](IMAGE_RELEASE.md#L147) also use Python.
- **Rust smoke coverage** — [`release-smoke`](../rust/tools/pm-tools/src/bin/release-smoke.rs#L199) can drive the same image probe. Its [Unix CLI tests](../rust/tools/pm-tools/tests/release_smoke.rs#L105) use a Docker stand-in. The ignored [`compare_legacy_driver_and_real_worker_over_loopback`](../rust/tools/pm-tools/tests/release_smoke.rs#L213) still runs [`proofmesh.worker` in mock mode](../rust/tools/pm-tools/tests/release_smoke.rs#L232) and [the Python driver](../rust/tools/pm-tools/tests/release_smoke.rs#L245). Switching the workflow driver would leave the image's Worker dependency in place.
- **Participant v3** — The [two-runner job](../.github/workflows/participant-v3.yml#L32) supplies a pinned `fallback` checkout. The harness imports its [legacy server and invites modules](../scripts/e2e_participant.py#L114), starts [PostgreSQL, the fallback, Rust Host and Compose](../scripts/e2e_participant.py#L124), and checks [Lean draft results through MCP and the queue](../scripts/e2e_participant.py#L68). On pull requests and dev, a [second invocation](../.github/workflows/participant-v3.yml#L79) exercises the [optional client archive](../scripts/e2e_participant.py#L171) generated by a pinned Client checkout. The separate Client bundle check belongs to that checkout.

## Runtime entry points

[`pyproject.toml`](../pyproject.toml#L18) registers `proofmesh` → `proofmesh.cli:main` and two standalone commands, discovers `proofmesh*` packages and ships SQL resources. The five source-tree tools have no console-script registrations.

| Consumer | Execution path |
| --- | --- |
| Worker images | [`deploy/Dockerfile.verifier`](../deploy/Dockerfile.verifier#L34) copies the archive and sets `python3 -I /opt/proofmesh/worker.pyz` as the entry point. The [participant and basic build checks](../deploy/Dockerfile.verifier#L40) run `--version`. The [v3 recipe](../deploy/verifier/Dockerfile#L3) replaces the archive and inherits its base image's entry point. [Compose](../deploy/verifier/compose.yml#L13) supplies Worker arguments and a separate Python heartbeat health check. |
| Installed Worker | [`proofmesh-verifier-worker.service.example`](../deploy/proofmesh-verifier-worker.service.example#L14) calls [`proofmesh verifier-worker`](../proofmesh/cli.py#L39). The installed Worker can [upgrade via pip](../proofmesh/updater.py#L88) and [restart via `proofmesh.cli`](../proofmesh/worker.py#L587). The [zipapp rejects self-update](../proofmesh/worker.py#L1639). [`pm-worker`](../rust/crates/pm-worker/README.md#L7) provides a protocol library with no packaged daemon. |
| Host and legacy database bootstrap | [`pm-host.service.example`](../deploy/pm-host.service.example#L12) starts Rust. [Serving and migration](../rust/crates/pm-host/src/main.rs#L61) are separate commands. The [quickstart](../README.md#L40) uses `pm-host --migrate`. [`proofmesh db-init`](../proofmesh/cli.py#L16) remains a legacy Python path through [`ProofMeshDB`](../proofmesh/db.py#L320) and the [packaged SQL reader](../proofmesh/schema/_source.py). |
| Goldbach | [Gateway service](../deploy/proofmesh-goldbach-gateway.service.example#L14) calls `proofmesh goldbach-gateway run`. [Points service](../deploy/proofmesh-goldbach-points.service.example#L12) runs `python -m proofmesh.goldbach_points`. [CLI dispatch](../proofmesh/cli.py#L42) also exposes `goldbach-sync` and `import-gap`, with standalone `proofmesh-goldbach-sync` and `proofmesh-import-gap` commands. |

The [gateway launcher](../proofmesh/goldbach_gateway.py#L82) dynamically loads [`proofmesh.goldbach_kproof_submit`](../proofmesh/goldbach_kproof_submit.py#L9). The [official gateway tool](../proofmesh/goldbach_gateway.py#L430), [sync tool](../proofmesh/goldbach_sync.py#L90) and [verifier's toolkit guard](../proofmesh/verifier.py#L411) come from separately configured checkouts. The verifier also uses inline Python for [Linux resource checks](../proofmesh/verifier.py#L342) and [Windows compiler startup](../proofmesh/verifier.py#L623). These calls fall outside this repository's `scripts/` count.

## Offline tools with partial Rust coverage

- **Checkpoint inspection** — [`pm-archive-inspect`](../rust/tools/pm-tools/src/bin/pm-archive-inspect.rs#L6) supports [stage statistics, state flaps, waterfalls and anomalies](../rust/tools/pm-tools/src/inspector/options.rs#L5). [`archive_inspect.rs`](../rust/tools/pm-tools/tests/archive_inspect.rs#L171) compares saved projections without executing Python. On the [synthetic anomaly fixture](../rust/tools/pm-tools/tests/fixtures/anomalies/README.md#L9), [Python exits 2](../scripts/checkpoint_inspector.py#L718) and the [Rust test expects exit 0](../rust/tools/pm-tools/tests/archive_inspect.rs#L383). Rust [uses archive integrity and matches for exit status](../rust/tools/pm-tools/src/inspector/scan.rs#L305). A caller checking severity must inspect `anomalies.has_critical` with `--anomalies` and handle [incomplete evidence](../rust/tools/pm-tools/tests/fixtures/anomalies/README.md#L7).
- **SQLite import** — [`pm-sqlite-import`](../rust/tools/pm-sqlite-import/src/main.rs#L43) has explicit dry-run, import and verify-only modes. It targets a migrated schema and [requires an empty target for import](../rust/tools/pm-sqlite-import/README.md#L31). The [Python CLI](../scripts/migrate_sqlite_to_pg.py#L2567) also supports `--truncate`. Rust [import tests](../rust/tools/pm-sqlite-import/tests/import.rs#L45) and [transaction tests](../rust/tools/pm-sqlite-import/tests/cases/transaction.rs#L55) cover preflight, writer races, rollback, retry, owner history and trigger restoration. These tests exercise the Rust CLI independently of the Python import suite.

## Retired Python tools and test drivers

The first five rows cover the [reference tools retired together](../rust/README.md#L34). All the historical files below are absent from this checkout. The last column distinguishes optional comparisons from dependencies of the current checks.

| Historical name | Current caller or replacement | Regression and remaining Python dependency |
| --- | --- | --- |
| `check_compat_matrix.py` | [Compatibility guide](compat-matrix.md#L7) → [`check-compat-matrix`](../rust/tools/pm-tools/src/bin/check-compat-matrix.rs#L225) | [Unit tests](../rust/tools/pm-tools/src/bin/check-compat-matrix.rs#L245) distinguish missing and corrupt inputs. The Worker build and client version checks above still use Python. |
| `check_host_contract.py` | [Contract instructions](INTERFACE_CONTRACT.md#L173) use [`check-host-contract`](../rust/tools/pm-tools/src/bin/check-host-contract.rs#L36). The [matrix engine probe](../rust/tools/pm-tools/src/bin/check-compat-matrix.rs#L46) calls the same [Rust library](../rust/tools/pm-tools/src/host_contract.rs#L138). | [`host_contract.rs`](../rust/tools/pm-tools/tests/host_contract.rs#L147) invokes the old script only with `PM_HOST_REFERENCE_PYTHON` and a historical `PM_REFERENCE_ROOT`. |
| `check_rust_layers.py` | [`ci.yml`](../.github/workflows/ci.yml#L62), [`ci-rust.yml`](../.github/workflows/ci-rust.yml#L86) and [staging](../.github/workflows/deploy-staging.yml#L52) run `check-rust-layers`. | [`layers.rs`](../rust/tools/pm-tools/tests/layers.rs#L6) has the equivalent opt-in via `PM_LAYER_REFERENCE_PYTHON` and `PM_REFERENCE_ROOT`. The [self-test output](../rust/tools/pm-tools/src/bin/check-rust-layers.rs#L244) preserves the old filename as text. |
| `check_verifier_image.py` | [CI](../.github/workflows/ci.yml#L61), [staging](../.github/workflows/deploy-staging.yml#L56) and [image build](../.github/workflows/participant-image.yml#L99) run [`check-verifier-image`](../rust/tools/pm-tools/src/bin/check-verifier-image.rs#L133) on recipe text. | [`verifier_recipe_cli.rs`](../rust/tools/pm-tools/tests/verifier_recipe_cli.rs#L5) replaces `test_repo_gates_verifier_image`. Matching Python entry-point text never starts a Worker. |
| `image_manifest.py` | [Image release instructions](IMAGE_RELEASE.md#L480) use [`image-manifest`](../rust/tools/pm-tools/src/bin/image-manifest.rs). | [`image_manifest.rs`](../rust/tools/pm-tools/tests/image_manifest.rs#L13) compares three checked-in outputs and invalid inputs. It needs no Python generator. |
| `check_summary_compat.py` | [`ci-rust.yml`](../.github/workflows/ci-rust.yml#L107) runs `check-summary-compat` against `pm-host` and a pinned `.compat-host` checkout. | The [full check](../rust/tools/pm-tools/src/bin/check-summary-compat.rs#L179) launches that checkout's `python -B -m proofmesh.server`. [Parser and count tests](../rust/tools/pm-tools/src/bin/check-summary-compat.rs#L289) run in Rust alone. |
| `export_pg_schema_bundle.py` | [`pm-schema-bundle`](../rust/tools/pm-schema-bundle/src/main.rs#L33) reads the [SQL manifest](../proofmesh/schema/sql/manifest.json). | [Rust CI](../.github/workflows/ci-rust.yml#L79) compares two exports and the [embedded bundle](../rust/crates/pm-data/src/migrate.rs#L33). The exporter runs independently of Python PG fixtures. |
| `check_archive_container.py` | [`offline_container_recovery`](../rust/crates/pm-host/src/archive/tests.rs#L440) in `pm-host` | Ignored Linux test requiring Podman and an existing image. [The container exercise](NODE_EVENT_ARCHIVE.md#L50) is separate from checkpoint analysis. |
| `test_deploy_templates.py`, `test_deploy_topology.py` | [`pm-tools/tests/deployment.rs`](../rust/tools/pm-tools/tests/deployment.rs#L32) | Eight static tests. [Linux CI](../.github/workflows/ci.yml#L60) includes three otherwise ignored Caddy tests. [Windows](../.github/workflows/ci.yml#L102) runs the default set. |
| `live_parity.py` | [`pm-service/tests/live_parity.rs`](../rust/crates/pm-service/tests/live_parity.rs#L172) | Rust migrates and seeds PostgreSQL 16, then checks captured projections. The old driver appears in [fixture provenance](../rust/crates/pm-service/tests/fixtures/live_parity_provenance.md#L44). |

## Remaining test callers (#499)

[`pyproject.toml`](../pyproject.toml#L29) selects `tests/`. [Linux CI](../.github/workflows/ci.yml#L50), [Windows CI](../.github/workflows/ci.yml#L103) and [staging verification](../.github/workflows/deploy-staging.yml#L49) run pytest. Both CI jobs also check `python -m proofmesh.cli --version`. [Staging](../.github/workflows/deploy-staging.yml#L109) reuses Rust CI on non-PR `dev` runs.

Six of the 26 test modules appear in the first table. Four directly load a script. The other two test the Worker probe and participant configuration. Some modules have wider coverage, including [Worker claim handling](../tests/test_worker_bundle.py#L216) and [checkpoint emission](../tests/test_checkpoint_log.py#L53). [`tests/conftest.py`](../tests/conftest.py#L11) supplies a disposable PostgreSQL schema. Its fixture skips when no database is configured unless PG tests are required.

| Contract | Other files under `tests/` |
| --- | --- |
| CLI, import boundaries and deleted-helper guards | [`test_import_boundaries.py`](../tests/test_import_boundaries.py#L25), [`test_deleted_modules_have_no_importers.py`](../tests/test_deleted_modules_have_no_importers.py#L31) |
| Schema bootstrap, upgrade, cancellation, restore and concurrency | [`test_pg_schema_migrations.py`](../tests/test_pg_schema_migrations.py#L277) |
| Worker admission and retry | [`test_worker_admission.py`](../tests/test_worker_admission.py), [`test_worker_admission_retry.py`](../tests/test_worker_admission_retry.py), [`test_worker_admission_startup.py`](../tests/test_worker_admission_startup.py) |
| Scheduling, resources and transport | [`test_capacity.py`](../tests/test_capacity.py), [`test_hardware.py`](../tests/test_hardware.py), [`test_presets.py`](../tests/test_presets.py), [`test_http_transport_replay.py`](../tests/test_http_transport_replay.py) |
| Compiler and verifier | [`test_compiler_cleanup.py`](../tests/test_compiler_cleanup.py), [`test_worker_compile_lock.py`](../tests/test_worker_compile_lock.py), [`test_verifier_core.py`](../tests/test_verifier_core.py), [`test_verifier_inventory.py`](../tests/test_verifier_inventory.py) |
| Goldbach gateway, recovery, settlement and import | [`test_goldbach_core.py`](../tests/test_goldbach_core.py), [`test_goldbach_pg_state.py`](../tests/test_goldbach_pg_state.py), [`test_goldbach_points.py`](../tests/test_goldbach_points.py), [`test_goldbach_recovery.py`](../tests/test_goldbach_recovery.py), [`test_goldbach_sources.py`](../tests/test_goldbach_sources.py), [`test_import_gap.py`](../tests/test_import_gap.py) |

### Python inside Rust checks

[`ci-rust.yml`](../.github/workflows/ci-rust.yml#L66) installs Python, pytest and psycopg. After the [Rust workspace tests](../.github/workflows/ci-rust.yml#L94), it [supplies a built Host to pytest](../.github/workflows/ci-rust.yml#L104) for `test_pg_schema_migrations.py -k release_migration`, runs the summary check above and [reads the Rust version with Python `tomllib`](../.github/workflows/ci-rust.yml#L120).

| When Python runs | Rust call sites |
| --- | --- |
| PG fixtures use `PROOFMESH_TEST_PYTHON` or `python3` to construct `proofmesh.db.ProofMeshDB` | Under `rust/crates/pm-data/tests/` see [account admin](../rust/crates/pm-data/tests/pg_account_admin_integration.rs#L293), [reads](../rust/crates/pm-data/tests/pg_integration.rs#L281) and [their shared helper](../rust/crates/pm-data/tests/pg_integration.rs#L319), [node CAS](../rust/crates/pm-data/tests/pg_nodes_cas_integration.rs#L42), [planner settings](../rust/crates/pm-data/tests/pg_planner_settings_integration.rs#L423), [queue](../rust/crates/pm-data/tests/pg_queue_integration.rs#L29) and [verifier workers](../rust/crates/pm-data/tests/pg_verifier_workers_integration.rs#L32). Also [`pm-service/tests/pg_selfcheck.rs`](../rust/crates/pm-service/tests/pg_selfcheck.rs#L22) and a [`pm-host` disconnect test](../rust/crates/pm-host/src/main.rs#L1178). |
| DB load benchmark prepares a schema the same way | [`pm_db_load`](../rust/crates/pm-data/src/bin/pm_db_load.rs#L84) and the [queue benchmark test](../rust/crates/pm-data/tests/pg_queue_integration.rs#L1417) reach [`bootstrap_canonical_schema`](../rust/crates/pm-data/src/bench.rs#L151). |
| Optional executor comparisons | [`guard.rs`](../rust/crates/pm-executor/tests/guard.rs#L26) uses `PM_GUARD_REFERENCE_PYTHON` when set. [`baseline.rs`](../rust/crates/pm-executor/tests/baseline.rs#L149) and [`lean_parity.rs`](../rust/crates/pm-executor/tests/lean_parity.rs#L12) require real Lean/Lake and the Python verifier and are ignored by default. |

[`parity_run`](../rust/crates/pm-bench/src/bin/parity_run.rs#L118) compares already running Hosts over HTTP. It launches no interpreter. The [old parity harness](317-acceptance-report.md#L12) and [earlier matrix measurement](compat-matrix.md#L39) describe historical scripts.

## Recheck from the repository root

These read-only searches list tracked paths and matched names. Check each match in context for job conditions, path filters, dynamic imports, generated entry points and ignored tests.

```sh
git ls-files -- '*.py' | cut -d/ -f1 | sort | uniq -c
git ls-files -- scripts/ tests/ rust/tools/pm-tools/src/bin/
git log --oneline --name-status --diff-filter=D adabfed..HEAD -- '*.py'
git grep -n -oE 'scripts/[[:alnum:]_]+\.py|worker\.pyz|python3?|pytest|ExecStart' -- .github/workflows deploy
git grep -n -oE 'spec_from_file_location|from scripts import|_load_script|PROOFMESH_TEST_PYTHON|REFERENCE_PYTHON|PM_EXECUTOR_PYTHON|python3|scripts/[[:alnum:]_]+\.py' -- 'tests/*.py' '*.rs'
git grep -n -oE 'scripts/[[:alnum:]_]+\.py|sys\.executable|runpy\.run_module|proofmesh[.a-z_]+:main' -- pyproject.toml 'proofmesh/*.py' 'scripts/*.py' README.md 'docs/*.md' ':!docs/493-python-inventory.md' ':!docs/RUST_TOOL_CALLERS.md'
```

The snapshot has 79 tracked Python files across `proofmesh/` (47), `scripts/` (5) and `tests/` (26 test modules plus one fixture file). A tool can leave this list while its package, a historical checkout or a generated archive still needs Python.
