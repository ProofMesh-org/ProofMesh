# Native PG16 regression gate

The [Rust workflow](../.github/workflows/ci-rust.yml) builds on the existing Linux runner. The [test script](../scripts/run_native_pg_tests.sh) copies Cargo test executables, the four tested CLI binaries and four synthetic JSONL inputs plus the compiler outcome and three Goldbach shell fixtures to a read-only mount in a non-root Debian container. The test process checks that `python` and `python3` are absent. It uses the disposable PostgreSQL service's network namespace for loopback SQL and HTTP. The build runner still has Python for the separate transition tests. No registry publication or remote Host is needed.

From the repository root, use a temporary PG16 server with schema creation rights, Docker and jq. Set `PG_CONTAINER_ID` to that server's container ID and `PROOFMESH_DATABASE_URL` to its **in-container loopback** URL on port 5432. Use only disposable test credentials. Run `bash scripts/run_native_pg_tests.sh`. Podman users can set `CONTAINER_RUNTIME=podman`. Discard the service after testing, including after a failure. The script prints each test and its result. Missing binaries, a filter matching zero tests, missing database configuration or test failures return nonzero. The live comparison checks the server major version. No alternate restricted-role DSN is passed in this gate.

## Reading the native CI summary

The [Rust runner](../rust/tools/pm-tools/src/bin/check-native-suite.rs) runs each selected test group serially inside the shared container. A missing executable, unsuccessful process, malformed or duplicate libtest summary, unexpected ignored case, or drop below the group’s minimum pass count fails the run. The only allowed ignore is `personal_process_registration_to_receipt` in `probe`, which requires the separate Lean toolchain. The cgroup case is excluded from the shared selection and required by exact name in its own container.

GitHub Actions shows a table for the two environments after a successful run. Count each row once. The log contains the individual names and any failures. These totals cover just the native selection. The workspace, historic release matrix and Python comparison results are separate. Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-native-suite` for negative summary fixtures.

## Historical pytest inventory

[The baseline](499-baseline.tsv) freezes 373 parameterized pytest IDs at `d31e57f7f6a152b214443d9fa52fcfd06a7b9e2d`. The initial `continuity` comparison used `81a3a583e0c1e8b8480b63a799b8aebac0b0d6f5`. That collection retained 361 IDs and removed 12. Its 76 new IDs are outside this baseline. Shared `conftest.py` fixtures and the standalone Live parity driver do not have their own IDs.

After the #499 retirement batch, 332 IDs are retained and 41 removed. All 41 removed IDs are mapped. The inventory still contains 373 frozen IDs.

The Rust CI workspace step runs all four groups on Linux with PostgreSQL 16 required. The [Python-free runner](../rust/tools/pm-tools/src/bin/check-native-suite.rs) repeats `capacity`, `pm_worker hardware::tests::` and the full `import` binary. The import guard scans the source checkout in the workspace step.

| Python file | Baseline IDs retired | Coverage and exceptions |
| --- | ---: | --- |
| `test_deleted_modules_have_no_importers.py` | 16/16 | [pm-tools import guard](../rust/tools/pm-tools/src/build_worker/imports.rs) scans the repository and checks seven forbidden spellings and eight permitted imports. |
| `test_capacity.py` | 6/6 | [pm-executor capacity](../rust/crates/pm-executor/tests/capacity.rs) exercises both missing and malformed statistics. |
| `test_hardware.py` | 3/3 | [pm-worker hardware](../rust/crates/pm-worker/src/hardware.rs) covers CPU topology, cache timing and mounted cgroups. |
| [test_sqlite_to_pg_migration.py](../tests/test_sqlite_to_pg_migration.py) | 4/5 | [Importer transactions](../rust/tools/pm-sqlite-import/tests/cases/transaction.rs) cover both writer races and both owner variants. The rollback test stays because only Python emits the checkpoint callbacks. It requires verify/error alone on failure, then verify/ok followed by commit/ok on retry. |

Collection before retirement found 34 cases. The only additions since the baseline were four trigger modes in the migration suite. All four retired with coverage in `capture_trigger_returns_to_its_original_mode`, outside the 29 retired baseline IDs.

| Coverage | IDs | Review rule |
| --- | ---: | --- |
| `mapped` | 191 | Inspect the named assertions and matching inputs. A mapping alone grants no permission to delete a test. |
| `partial` | 92 | A related test exists. Keep the original for differences described in `qualification`. |
| `legacy` | 90 | Keep the original behavior under test pending a replacement or an approved retirement. |

`rust_target` lists comma-separated `path#function` references or `-` for an outstanding gap. The inventory check validates all references, uniqueness, the sorted ID digest and the classification of removed IDs. It runs with the source checkout. A missing case, stale secondary target, path traversal, duplicate ID or unmapped removal must fail validation. Counts describe review coverage only. Record actual passes, failures and ignored tests from the individual runs.

To reproduce the ID digest, use a disposable checkout with the historical pytest dependencies installed. Run from the repository root with an empty temporary directory in `reference`.

```bash
set -euo pipefail
git archive d31e57f7f6a152b214443d9fa52fcfd06a7b9e2d tests proofmesh scripts pyproject.toml | tar -xC "${reference:?}"
(cd "$reference" && python -m pytest -q --collect-only tests | grep '^tests/' | LC_ALL=C sort | sha256sum)
# 6f02798cd54f35e6c179be5256f665fc30c50353fb3639ae5ba7d00def48c7b0
cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test legacy_inventory
```

## Assertion mapping for this group

| Earlier fixture or behavior | Native target and expected result |
| --- | --- |
| Legacy checkpoint output and analysis | Resolve the enable switch, file and threshold with injected configuration. The four-row archive fixture requires a missing Worker claim, an oscillating task with hashed identity and a critical bridge finding. Default exit 0 becomes 2 with `--fail-on-critical`. Keep Python exception context manager coverage. |
| Strict and template guards | [Static proof fixtures](../rust/crates/pm-executor/tests/verification.rs) check an allowed Mathlib import, forbidden axiom, native decision, unapproved import and strict versus template placeholders. No compiler is available to approve any proof. |
| Goldbach certificate snapshot | Existing PG planner/settings integration checks current merge version, source and artifact digests, corrupt artifacts, stale merge and missing jobs. The same test checks malformed and non-array dependency JSON and the source returned for both `lean` and `kproof`. |
| Personal Worker startup | [Process tests](../rust/crates/pm-worker/tests/startup/mod.rs) check token file permissions, URL errors, bundle argument replay and a Lean heartbeat. Truncated HTTP bodies and bad status lines retry in daemon mode, while `--once` stops. A complete invalid JSON response or 403 stops. Both modes reject conflicting flags. Startup checks explicit options, personal scheduling constraints and shared mode prerequisites without granting team admission. |
| Goldbach recovery across full and priority scans | [PG16 recovery](../rust/crates/pm-data/tests/pg_goldbach_sync/recovery.rs) checks terminal observations through withdrawal, duplicate retirement history, disabled focus, stale writers, paused tasks and independent deadlines across reconnects. Observe task row blocking before the competing writer commits or rolls back. External checkout and Python callback assertions remain in the old suite. Rust records rate-limit deferrals separately from completed runs. |
| Worker valid extension lists | The wire validator accepts all three lists together, empty or containing Mathlib, with absent, null or named profile. Invalid JSON numbers cannot produce a lease or a TRANSPORT receipt. |
| Goldbach gap, policy, retry and sync | The `pm_domain` tests use in-memory values. They cover public projection, policy version conflicts, bounded retries, ambiguous receipts and rate limits without an official CLI or outbound requests. |
| `pm-service/tests/live_parity.py` | [live_parity](../rust/crates/pm-service/tests/live_parity.rs) checks frozen public and private projections with and without attribution columns. Changing status to OPEN or inserting a public member key must fail comparison. See [fixture provenance](../rust/crates/pm-service/tests/fixtures/live_parity_provenance.md). |
| `tests/test_capacity.py` recovery, parent and host bounds | [capacity](../rust/crates/pm-executor/tests/capacity.rs) uses injected procfs and cgroup trees. Pause at 1 GiB, resume after three samples at 5 GiB. Parent remaining 4 GiB and host available 3 GiB bound the 8 GiB group. |
| Same file, missing and malformed inactive file counters, clamp and hybrid hierarchy | `missing_or_invalid_stats_use_raw_usage` covers both inputs at 1 GiB. `clamps_reclaimed_cache` caps at 8 GiB. `hybrid_prefers_explicit_v1_memory` expects two OOM kills and 1 GiB free. |
| `tests/test_hardware.py` CPU blocks, refresh interval, mounted cgroup | [hardware tests](../rust/crates/pm-worker/src/hardware.rs) check socket/core pairs, first model and clock, sample reuse through 59.999 s and refresh at 60 s, malformed throttle lines, parent traversal and disk statistics. The shared run filters out the 512 MiB test. A separate read-only container with no network or database credentials executes it by exact name and requires one pass. Count that result separately from the shared run. |
| `tests/test_http_transport_replay.py` lost POST response | [recovery tests](../rust/crates/pm-worker/src/transport/recovery_tests.rs) truncate a 200 after the whole claim, kill a child after a completion POST, reopen the journal and reject replay. These cover the Worker POST path. Keep Python coverage for the bodyless POST, PATCH, GET, HEAD and both PUT body variants. |
| Python schema setup for Worker health and inventory | [pg_selfcheck](../rust/crates/pm-service/tests/pg_selfcheck.rs) preserves six cases including role changes, handoff, stale hardware, pagination and personal claims. [Worker repository](../rust/crates/pm-data/tests/pg_verifier_workers_integration.rs) checks ownership, cooldown and retry after inventory rollback. Both apply the embedded bundle to fresh schemas. |
| `tests/test_worker_bundle.py` four `test_run_once_discards_*` groups | [Lease parser](../rust/crates/pm-worker/src/lease.rs) rejects six invalid envelopes, five non-object jobs, three missing fields and fifteen invalid lease values. Non-finite JSON tokens fail at decode. An oversized integer preserved by the JSON parser must fail the TTL check. For typed invalid replies the next idle and valid claims remain usable. The [HTTP tests](../rust/crates/pm-worker/src/transport/draft_roundtrip.rs) require zero execution and completion calls and a fresh claim ID on the next direct call. Keep these cases partial because the Rust daemon exits on `InvalidReply` while the Python loop returns false. |
| `tests/test_compiler_cleanup.py` all four local/bounded combinations | [lifecycle](../rust/crates/pm-executor/tests/lifecycle.rs) checks a successful launcher, captured output and actual termination of a child with redirected streams. The Rust executor has a single bounded Linux path. Python still checks unbounded and Windows-specific behavior. |
| `tests/test_worker_compile_lock.py` shared readers, exclusive builders and withdrawal | [workspace_tests](../rust/crates/pm-executor/src/lib.rs) checks two concurrent read handles, blocked writers, blocked reads under a writer, deadlines and reacquisition after cancellation. A timed-out cache build leaves the pinned artifact unchanged until both readers release it. Settings tests divide the CPU grant across effective slots. Rust uses independent file descriptions and does not reproduce Python's reentrant upgrade API. Keep the Python thread, upgrade and automatic slot selection cases. |
| `tests/test_presets.py` explicit options and default slot budgets | [settings tests](../rust/crates/pm-executor/src/settings.rs) check explicit overrides, resource budgets and toolchain selection. They do not exercise argparse abbreviation, zipapp detection or command redaction. |
| `tests/test_verifier_inventory.py` build identifiers and name-only inventory | [inventory tests](../rust/crates/pm-worker/src/inventory.rs) check unknown versus empty module builds, ordered paged delivery, environment identity, invalid profiles and mirrored inventories. Replacing the supplied Toy.Other build changes the environment identity across all three lanes. They do not prove the Python scanner cache, selected rehash or concurrent artifact selection. |
| `tests/test_goldbach_pg_state.py` and `test_goldbach_recovery.py` independent cursors, priority and retirement | [pg_goldbach_sync](../rust/crates/pm-data/tests/pg_goldbach_sync.rs) checks independent checkpoints, stale scheduler writes, full and priority transitions and rollback of invalid batches. |
| `test_goldbach_recovery.py` concurrent intent and recovery after acceptance | [pg_goldbach_intent](../rust/crates/pm-data/tests/pg_goldbach_intent.rs) checks six simultaneous callers, stable idempotency keys and UUIDs, and preservation of earlier entries. [pg_goldbach_receipt](../rust/crates/pm-data/tests/pg_goldbach_receipt.rs) checks local recovery, repeated reconciliation, redaction and unchanged unrelated jobs. No upload occurs. |
| Gateway restart and Host synchronization | [gateway_scan](../rust/crates/pm-host/tests/gateway_scan.rs) rejects stale writes after a rate limit. [host_sync](../rust/crates/pm-host/tests/host_sync.rs) uses a loopback server and fixed catalogue script. Preview must preserve the cursor, 429 must defer, and a committed change emits one checkpoint. |
| Missing or conflicting upload evidence | [gateway_status_evidence](../rust/crates/pm-host/tests/gateway_status_evidence.rs) checks a simulated local CLI. [reconcile_upload_cli](../rust/crates/pm-host/tests/reconcile_upload_cli.rs) verifies preview, apply and repeat under PG16. Ambiguous observations must preserve the prior state. No official CLI or actual upload runs. |
| Policy rejections and capped delay | The submit state machine requires confirmed absence. HTTP 400, 403, 404, 409 and 422 produce one terminal count, zero retries and no changes on repeat. Keep the legacy claim tests and dispatch count checks. |
| `test_import_gap.py` and offline selection | [pg_goldbach_import](../rust/crates/pm-data/tests/pg_goldbach_import.rs) checks exact lease matching, public fields, atomic import and repeated application. Keep the URL forwarding and decomposed skeleton tests because this database suite does not exercise those CLI branches. |
| `test_pg_schema_migrations.py` summary cursor, partial indexes and upgrade from version 3 | [PG16 parity cases](../rust/crates/pm-data/tests/common/migration_parity.rs) run inside `postgres_schema_migrations_contract`. Both writer orders must show blocking and two cursor increases. Replay migration 1 after removing six indexes. Verify the version 4–9 SQL without current base DDL in a rolled-back transaction, then run the migrator twice. A settings version of zero must fail with SQLSTATE 23514. Two empty-board reclaims must acquire leadership and report zero. Keep the cross-release matrix and Python bundle comparison. |
| Python bootstrap in the five other repository suites | [Shared setup](../rust/crates/pm-data/tests/common/bootstrap.rs) applies the embedded migrations. `pg_integration` checks reads, read-only sessions and schema errors. Account and planner tests cover membership and writes. Node CAS and queue tests cover contention, idempotent replay, trust and capacity limits. The benchmark creates a new `pm_bench_` schema exclusively and rejects an existing one. |
| Host startup and disconnect | `prover_disconnect_returns_committed_stop_while_notices_are_locked` deletes migration 6 in a disposable schema, requires Host startup to fail, reapplies the bundle and checks that locked notices do not undo a committed disconnect. |
| `tests/test_sqlite_to_pg_migration.py` rollback, precheck race and locked recheck | [Transaction cases](../rust/tools/pm-sqlite-import/tests/cases/transaction.rs) invoke the real importer. Verify failure leaves the data and prior sequence untouched. A writer between checks survives. A writer after the locked check is blocked. |
| Same file, owner backfill and event capture | `owner_history_is_preserved_with_and_without_source_owner_table` tests both source shapes, retains retired owners and rejects a changed anonymous owner. `capture_trigger_returns_to_its_original_mode` checks disabled, ordinary, replica and always modes before and after import. |
| `tests/test_checkpoint_log.py` disabled and redacted JSONL | `checkpoint_sink::tests::disabled_creates_nothing_and_enabled_persists_only_redacted_failure` checks no directory on disable, one private line on enable, redaction, rounded timing and unique slow flags. The Python exception context manager remains separately tested. |
| `tests/test_checkpoint_log.py` cross-service inspector | [Archive CLI tests](../rust/tools/pm-tools/tests/archive_inspect.rs) compare stage statistics, waterfalls, state transitions, anomaly joins and redaction against stored outputs. Keep legacy producer tests and distinct severity exit codes. The 25-hour synthetic rotation exercise does not measure live staging time. |
| Host replay and archive CLI | `event_replay_cli` checks read-only cursor and time ranges, invalid windows and output reuse. `archive_capacity_cli` checks numeric output and unchanged data. The cross-node drill checks missing IDs, duplicates, torn records and unreadable input. |
| `tests/test_verifier_core.py` static guards and memory failures | `guard`, the MCP scoped fragment checks and `frozen_statement_guard_preserves_local_simp_boundaries` cover imports, local modifiers, rejection of variable hypotheses and forbidden commands. `probe_outcomes_preserve_python_execution_contract` distinguishes shell exit 134 and SIGABRT from quoted diagnostics, notes and a successful compiler run. The verification binary checks the same six abort cases through the verifier, including compiler evidence and outcome accounting. Python retains mock success, independent module status and receipt metadata. |
| `tests/test_worker_probe_host.py` control-plane probes | The `probe` integration suite launches the actual Worker binary against a loopback fixture. It checks heartbeat rejection, admission 404, claim 400 and 403, instance continuity, retirement, empty and claimed responses, secret removal and conflicting CLI modes. The native report omits arbitrary HTTP error bodies. It supports only literal loopback and does not perform team enrollment. |
| Worker lifecycle and migration | [Host HTTP](../rust/crates/pm-host/src/tests/worker_http.rs) covers real loopback HTTP, inventory and in-process receipts. [Lease tests](../rust/crates/pm-worker/src/lease.rs) check cancellation of a real process and timeout fencing. [Migration contract](../rust/crates/pm-data/tests/pg_migration_integration.rs) covers bootstrap, races and repair. The separate release restore suite still uses Python. |

For a failure check, run `env -u PROOFMESH_DATABASE_URL PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml -p pm-service --test pg_selfcheck postgres_personal_claim_selects_only_the_members_draft`. Expect a named failure and Cargo exit 101. To revert this group, restore the previous workflow and both fixture bootstraps together. Retain the earlier pytest commands until the remaining paths and parameterized cases have reviewed equivalents.

## Issue #499 Worker bundle, presets and HTTP review

All 57 reviewed IDs remain in pytest. The [inventory](499-baseline.tsv) links each one to its Rust assertions. The counts below exclude IDs already mapped or classified as legacy before this review.

| Suite | Reviewed | Newly mapped | Still partial |
| --- | ---: | ---: | ---: |
| Worker bundle | 38 | 4 | 34 |
| Presets | 11 | 3 | 8 |
| Admission startup | 7 | 2 | 5 |
| HTTP replay | 1 | 1 | 0 |
| Total | 57 | 10 | 47 |

- **Bundle**. The [builder tests](../rust/tools/pm-tools/tests/build_worker.rs) compare complete schema-1 argv for Lean, mock and empty metadata, exclude the Docker image from heavy argv and check the GPU error text and exit code. A real checkout build verifies archive membership, launcher, protocol, size and SHA-256. Python still runs the archive under `-I` for version and help. The [native CLI](../rust/crates/pm-worker/tests/startup/mod.rs) uses a generic configuration error for exposed or empty token files. Python checks specific permission and empty-file messages. The three backend cases retain Python's warning for either legacy value, its conversion of mock to Lean, and the explicit development mock switch. Rust accepts Lean silently and rejects both mock forms.
- **Malformed claims**. All 29 [HTTP cases](../rust/crates/pm-worker/src/transport/draft_roundtrip.rs) now follow rejection with an idle response and a successful completion on the same registration and journal. The valid job reuses the original job ID and epoch. Python returns false and inspects counters and thread-local state. Rust returns `InvalidReply` and the daemon exits before another tick. Infinity and NaN fail at JSON decoding in Rust, while Python supplies floats directly.
- **Presets**. [Typed settings](../rust/crates/pm-executor/src/settings.rs) cover both default sets, explicit overrides, admission opt-in and rejection of `cluster`. Eight cases still need argparse destination tracking, abbreviation or full negative flag parsing, explicitly stated null values, dictionary key checks against parser actions, shell replay of ops settings or the URL diagnostic from `--print-command`. The native CLI replays a personal argv array and rejects the print switch itself.
- **Admission**. The [probe](../rust/crates/pm-worker/tests/probe.rs) issues one admission GET and distinguishes complete malformed JSON from HTTP 403 without retrying either. It reports transport failure for a short fixed body with a valid JSON prefix, incomplete chunks and a bad status line. Five cases still require Python's admission retry loop. It logs `IncompleteRead` or `BadStatusLine`, waits one second before recovery (including a gzip policy after truncation), and exhausts seven attempts after waits of 1, 2, 4, 8, 15 and 15 seconds. The native probe is single-shot. Personal daemon retries apply to heartbeat and stop immediately under `--once`.
- **Replay**. The [socket test](../rust/crates/pm-worker/src/transport/recovery_tests.rs) reads the complete claim POST on the heartbeat connection, then loses the response or holds it past the timeout. Client EOF and an empty accept queue show closure and zero fresh requests. The six other urllib method and body variants remain legacy.

## Issue #499 remaining legacy parity batch

This batch closes the remaining 51 `legacy` IDs in the eight retained Python files as one review unit. The final inventory has 1 newly added Rust test and 1 ID upgraded to `partial`. The 50 IDs that remain `legacy` are retained for concrete runtime boundaries.

- 21 `test_presets.py` IDs remain Python-only because replay command rendering, URL user-info redaction, argparse abbreviation semantics, console-script versus zipapp detection and legacy print-command exit behavior belong to the Python Worker CLI.
- 7 `test_goldbach_pg_state.py` IDs remain Python-only because they exercise legacy Goldbach CLI backend selection, the no-database startup gate, file-state opt-in and sidecar cleanup. Rust PG tests cover the persisted records and reconnect behavior, while they do not launch that CLI.
- 6 `test_http_transport_replay.py` IDs remain Python-only because they assert the old urllib connection-pool retry matrix for bodyless POST, PATCH, GET, HEAD and PUT requests. The Rust Worker transport test covers the claim POST lost-response safety path.
- 6 `test_import_gap.py` IDs remain Python-only because they assert importer CLI argument forwarding, decomposed skeleton rejection before database construction and URL request payload shape. Rust PG import tests cover atomic database import after CLI parsing.
- 3 `test_import_boundaries.py` IDs remain Python-only because they inspect the live Python module graph and console entry-point version output. There is no equivalent Rust import graph or Python console script.
- 5 `test_goldbach_recovery.py` IDs remain Python-only because they classify and redact diagnostics emitted by the official legacy CLI. Rust retry tests cover policy decisions and terminal accounting without invoking that CLI.
- 1 `test_checkpoint_log.py` ID remains Python-only because it checks the Python exception context-manager protocol. Rust covers checkpoint file creation, redaction, timing and archive analysis.

## Issue #499 Goldbach partial review

Six of 33 retained cases moved to `mapped`. The other 27 still require Python. Counts refer to frozen pytest IDs, including parameter variants. The review leaves all Python tests in place.

| Suite | Reviewed | Mapped in this batch | Still partial |
| --- | ---: | ---: | ---: |
| `test_goldbach_core.py` | 8 | 3 | 5 |
| `test_goldbach_pg_state.py` | 3 | 1 | 2 |
| `test_goldbach_recovery.py` | 22 | 2 | 20 |

[Domain contracts](../rust/crates/pm-domain/tests/goldbach_core.rs) check normalization, transitions, identity and explicit HTTP status classification. The [planner settings fixture](../rust/crates/pm-data/tests/pg_planner_settings_integration.rs) exercises the same format filter used by the gateway. [PG outbox cases](../rust/crates/pm-data/tests/pg_goldbach_sync/outbox.rs) run inside `pg_goldbach_sync`. They cover pool settings, root creation, priority timing, pending UUID and deadline persistence, contention, an injected zero-row insert and receipt recovery. The [Host dispatch fixture](../rust/crates/pm-host/tests/dispatch_cli.rs) counts actual calls to a local stand-in across disconnect and replay. Registration ends at `submitted`. A later verdict is separate.

The remaining comparisons are grouped by the exact behavior still needed.

- **Core (5)**. Both memory and PG owners hold a dispatch callback open while another caller competes. Rust reservations protect one key, while the Host sender lock spans a schema. Python also exercises child exit 31 followed by a second attempt and both backends' four ordered JSONL dispatch events, including keys and timings.
- **PG state (2)**. PG settings CAS clears each deadline independently and preserves the old mixed cursor. Keep Python dashboard projection, explicit clear methods and the restarted CLI reaching Gateway without either sync callback.
- **Recovery (4 gateway variants)**. Keep the Git checkout, automatic timeout, blocked claim replacement, blocked submit reset and saved receipt paths. Python checks claim and upload counts, final accepted verdict, published SHA, report totals and absence of sidecars.
- **Recovery (8 failure and restart cases)**. Keep the claim probe and progress commit crash, five claim rejection callbacks (400, 403, 404, 409, 422), bare 503 retry dispatches and the timeout-after-acceptance PG reopen with zero sidecars. Rust checks the 104 and 112 deadlines and three reservations with one UUID only after confirmed absence. An ambiguous upload waits for evidence. The PG fixture records completed runs before setting the deadline because Rust rejects completion during live backoff.
- **Recovery (5 scheduling cases)**. Keep full and priority callback order, rate-limited probe counts and returned report lists. Rust counts deferrals separately from completed runs. The three paused-focus variants still require working-checkout status calls and Python focus results.
- **Recovery (3 manual retries)**. Both bound claim markers must survive with attempt 2 and the same claim UUID. The Python upload test reopens a one-attempt timeout. Rust requires confirmed absence, then checks one new reservation with the original UUID and refusal to reopen a saved receipt.

## Remaining comparisons

## Issue #499 Worker and Verifier batch

The six retained legacy files in this batch contain 44 pytest IDs. The review
closed two IDs to `partial` coverage and kept 42 as `legacy`. The partial
coverage is deliberately narrow. Rust now checks the admission URL transport
rules, including secure remote URLs and HTTP loopback exceptions, and its
compiler workspace test checks shared-reader and exclusive-writer locking.
Those tests do not cover Python's tier normalization, canonical admission
fingerprints or automatic verifier-slot sizing.

The 42 retained legacy IDs remain required because the current Rust Worker has
no team-admission challenge, grant-reuse or certificate-export path. The eight
startup cases and four retry cases exercise the Python admission-policy HTTP
reader, including incomplete gzip and chunked bodies, malformed status lines,
retry limits and permanent errors. The six stage cases exercise challenge,
baseline, L1, L2 and certificate failure redaction plus grant suppression.
The mock-verifier case depends on the Python mock backend. The tier and digest
parts of the other verifier case remain Python-only. The remaining 22 Worker bundle cases depend on the direct
Python result helper, AXIOMS and queue routing, non-finite JSON parsing, or
legacy scheduling and backend compatibility flags. The two compile-lock IDs
also retain Python's slot-count assertions. None of these legacy cases is a
PostgreSQL test, so they remain in this document to keep the native inventory
and its reason for retention together.

The original `d31e57f` pytest inventory has 373 parameterized IDs across 23 test modules, plus the shared `conftest.py` and separate Live driver. At `81a3a58` there are 437 pytest IDs. Of these, 361 keep the same ID and 76 were added. The 12 earlier IDs absent from this checkout are the 11 deployment tests in [deployment.rs](../rust/tools/pm-tools/tests/deployment.rs) and the combined repository gate split across [layers.rs](../rust/tools/pm-tools/tests/layers.rs) and [verifier_recipe_cli.rs](../rust/tools/pm-tools/tests/verifier_recipe_cli.rs). Matching IDs indicate inventory overlap only.

The [draft HTTP tests](../rust/crates/pm-worker/src/transport/draft_roundtrip.rs) exercise the daemon after registration, using a loopback Host and a disposable completion journal. The 104 cases cover 81 malformed extension lists, three missing extension lists, seven invalid import lists, a missing allowed-import list, six fingerprints and six finite malformed budgets. Each invalid input must skip the execution callback, report once and leave no pending completion. The budget cases also check an idle claim. A subsequent valid epoch on the same registration executes once, with both epochs confirmed in the journal. The instrumented executor substitutes for Lean. Successful return, no pending record and the next successful job check slot release in the synchronous Rust worker. Python tracks this using two internal counters.

Keep the legacy verification input tests. In particular, the 81 malformed extension cases cover three fields, nine values and three profile states. Python sends a retryable TRANSPORT completion for a valid lease with malformed input. The Linux daemon now checks these fields before execution and returns the same non-counting TRANSPORT outcome for an otherwise valid L1 draft lease. The [wire tests](../rust/crates/pm-worker/src/lease/wire.rs) also exercise missing lists, malformed imports, invalid budgets and local environment fingerprints. The public typed claim API continues to reject invalid jobs. JSON syntax errors, including non-finite tokens, cannot establish ownership and do not generate a completion. Job-specific fingerprints remain unsupported. The [process test](../rust/crates/pm-worker/tests/probe.rs) checks one malformed completion, duplicate suppression and compiler recovery on the next epoch. The Host PG16 fixture checks that a transport failure with remaining attempts returns to QUEUED while a Lean diagnostic produces FAILED. Team admission and scheduling flags, Goldbach, remaining schema upgrades and historical checkpoint assertions still require separate review.

The runner sets `PM_NATIVE_TEST_DIR=/suite` only inside its container. The Worker, Host, importer and archive integration tests resolve their child executables there. The archive input directory contains only the four known synthetic samples. Expected JSON remains embedded at build time. Normal Cargo runs use Cargo's executable paths and tracked fixture directories. For local review run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-sqlite-import --test import -p pm-tools --test archive_inspect` against disposable PG16 with `PROOFMESH_REQUIRE_PG_TEST=1`.
