# Legacy stage-statistics parity

`pm-archive-inspect --stage-stats` adds `stage_stats` and `stage_stats_input` to the usual archive report. Use it with original `pm.checkpoint.v1` JSONL. The default report and integrity exit codes are unchanged. The optional report counts matching physical rows, including duplicates, after UTC and ID filters and before `--limit`. Exact percentiles retain one latency per included row in memory. v2 archive records cannot reconstruct original stage names, slow flags, or fractional latency. `normalized_v2_rows_excluded` counts them explicitly.

For supported v1 producer labels, field names and calculations match Python `compute_stage_stats`: missing/null elapsed time contributes zero, `ok` and `fallback` are successful, only literal `true` counts as slow, and flags count per occurrence. Services sort by name. P50/P95/P99 use linear interpolation at `p × (n−1)`. Durations round to two decimal places and error rates to four. Negative, nonnumeric and unrepresentable latency inputs are excluded with a count. The inspector's ordinary validity rules still apply. Unknown stage and flag labels are grouped as `other` so arbitrary input strings never appear in diagnostic exports.

`input.jsonl` contains eight synthetic records in three stages. `expected.json` is the complete `stage_stats` object from the retained Python reader. From the repository root, reproduce the comparison:

```sh
fixture=rust/tools/pm-tools/tests/fixtures/stage-stats
python3 scripts/checkpoint_inspector.py --file "$fixture/input.jsonl" --json-out /tmp/pm-stage-reference.json
cargo run --locked --manifest-path rust/Cargo.toml -p pm-tools --bin pm-archive-inspect -- --file "test=$fixture/input.jsonl" --limit 0 --stage-stats > /tmp/pm-stage-rust.json
python3 -c 'import json; load=lambda p: json.load(open(p))["stage_stats"]; assert load("/tmp/pm-stage-reference.json") == load("/tmp/pm-stage-rust.json")'
```

The synthetic deadlock causes the Python anomaly report to exit 2. The archive integrity report exits 0. Both programs report five heartbeat rows and a P95 of 13.87 ms. The Rust regression also exercises filtered, v2, unknown-label, and invalid-latency inputs.
