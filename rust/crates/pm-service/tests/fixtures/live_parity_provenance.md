# Live parity reference

`live_parity_expected.json` contains the assertion fields captured from commit `7b997c605eb06ccae4ac879435e689b3fdedeb01` before the Rust test port. Its Python driver is byte-identical to the driver in the R7 inventory baseline `d31e57f7f6a152b214443d9fa52fcfd06a7b9e2d` (Git blob `52521c2166baebefdc4930adccd039e0311c6ef3`).

The historical driver applied its Python schema bootstrap and seed to an isolated PostgreSQL 16.15 schema, invoked that commit's Rust `project_fixture_snapshots` test with clock `1800000000`, then checked the snapshots in Python. Both the Rust projection test and the Python assertions passed. The capture used Python 3.14.10, psycopg 3.3.10, rustc 1.100.1, the baseline lockfile, and synthetic records. No replacement seed or test contributed expected values.

## Run the replacement gate

Set `PROOFMESH_DATABASE_URL` to a disposable PostgreSQL 16 database where the test role can create a schema. From the repository root run:

```sh
PROOFMESH_REQUIRE_PG_TEST=1 cargo test --locked --manifest-path rust/Cargo.toml \
  -p pm-service --test live_parity -- --nocapture
```

The integration test uses the embedded Rust migration bundle, loads `live_parity_seed.sql`, and compares both audiences against the frozen JSON. It runs the comparison again after dropping the two attribution columns from its own isolated schema. The negative case requires comparison failure on both a terminal status changed to `OPEN` and a public completion with `member_key: null`.

Both test cases passed on PG 16.15 (exit 0). The compiled test executable also passed directly with an empty `PATH` and a nonexistent `PROOFMESH_TEST_PYTHON`. With the required-PG flag and no database URL the database case failed with exit 101. Without either setting the database case reports an environment skip on stderr and exits successfully, so a required CI job must set the flag.

## Reproduce the source snapshots

Export `PROOFMESH_DATABASE_URL` for a disposable PostgreSQL 16 database that allows schema creation. From a checkout of the exact capture commit, with Cargo, Bash, and Python with psycopg 3 on `PATH`, run the following. The wrapper saves the emitted JSON before the driver deletes its temporary directory. The driver then performs its original checks.

```bash
set -eu
export PM_CAPTURE_DIR="$(mktemp -d)"
cargo test --locked --manifest-path rust/Cargo.toml -p pm-service \
  --test live_parity --no-run --message-format=json > "$PM_CAPTURE_DIR/build.jsonl"
export PM_BASELINE_BINARY="$(python3 - "$PM_CAPTURE_DIR/build.jsonl" <<'PY'
import json, sys
with open(sys.argv[1]) as rows:
    [binary] = [r['executable'] for line in rows if (r := json.loads(line)).get('executable')
                and r['target']['name'] == 'live_parity']
print(binary)
PY
)"
cat > "$PM_CAPTURE_DIR/observe" <<'SH'
#!/bin/sh
set -eu
"$PM_BASELINE_BINARY" "$@"
cp "$PM_PARITY_OUTPUT" "$PM_CAPTURE_DIR/snapshots.json"
SH
chmod +x "$PM_CAPTURE_DIR/observe"
PM_PARITY_TEST_BINARY="$PM_CAPTURE_DIR/observe" python3 rust/crates/pm-service/tests/live_parity.py
```

## Field selection

Copy the leaf values at the paths shown in `live_parity_expected.json` from the corresponding audience snapshot. Select `tasks_summary` by `task_id` and the attributed model by `model_id`. The private tasks appear in `parity`, `unindexed` order in the reference. Other lists of records use the same positions as the original assertions. Compare arrays of scalar values and `failure_history.by_class` in full. Preserve the total token count as an arbitrary-precision JSON integer. The historical driver also requires that the first public completion omit `member_key` entirely. Check key absence separately so a JSON null fails the test.

This field-level capture retains synthetic private values needed by the assertions. The original driver did not compare the entire snapshots. The captured schema has the `exploration_events.model_id` column and exercises the `research-model` branch. The historical fallback used `unknown` when the column was absent.

## Pre-attribution schema

`live_parity_legacy_model.json` contains the two asserted fields from the `unknown` model row in a separate run of the same baseline. To reproduce, insert the following immediately before `attributed = seed(db)` in a scratch copy of the historical driver beside the original. The transaction affects only the fresh schema created by `temporary_schema` for this run.

```python
    with db.transaction() as conn:
        conn.execute("ALTER TABLE exploration_events DROP COLUMN model_id, DROP COLUMN harness")
```

The column probe returned false, and both the projection and all historical assertions passed. The private `unknown` row reported `research_self_reported_tokens` of 13. The canonical capture was also repeated against a second fresh schema and produced the same selected values.
