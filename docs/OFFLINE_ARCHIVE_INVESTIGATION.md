# Offline investigation from a node snapshot

Build `cargo build --locked --manifest-path rust/Cargo.toml -p pm-tools --bin pm-archive-inspect`. Copy the executable to the offline observer. It needs neither a database nor a Host connection. Mount each node snapshot read-only. Use short non-sensitive node aliases rather than machine names. Scan a stopped writer or a coherent filesystem snapshot; concurrent rotation can make a file disappear, and a live reserve can change mid-read.

1. Take the task, request, trace or event ID from the alert. A correlation filter accepts the original ID (hashed locally) or `sha256:<already hashed ID>`. `--event-id` takes the actual 64-character event digest. Multiple filters are ANDed. Do not pass credentials or customer text as identifiers.
2. Query the local volumes or explicit legacy/exported JSONL files. This repository example uses the synthetic F1 task and an inclusive UTC start, exclusive UTC end.

```sh
pm-archive-inspect --file example=contracts/events/trace.jsonl --task-id task-1 \
  --from 2026-01-01T00:00:00Z --until 2027-01-01T00:00:00Z --format text
pm-archive-inspect --node host=/snapshots/host --node worker=/snapshots/worker \
  --node gateway=/snapshots/gateway --task-id task-1 --format json > incident.json
```

3. The fixture returns six task-associated IDs and exits 0. Follow `job.queued`, `worker.claim`, `worker.complete`, `job.verified`, and `gateway.receipt` using the shared correlation digests and lease/outbox fields. `worker.complete` alone does not establish Host acceptance. Display order uses `stored_ms`, falling back to `source_ms` only when storage time is unknown. The output records that choice. Equal clock values sort by local location for reproducibility. Across nodes clocks cannot establish causal order.
4. Inspect `nodes.*.segments` and `gaps` (inclusive ranges between observed sequences), duplicate samples, bad-line byte offsets and the input label. Only committed reserve slots count. Global structural findings cover all scanned files, including outside the requested window; event counts and duplicate IDs cover matching rows only. A missing first/last segment or a missing event inside an intact segment needs independent expected IDs. Pass `--expected-ids ids.txt` with one lowercase digest per line for the selected query. A duplicate ID may be an outbox replay or legacy fingerprint collision. Repeated IDs remain visible in rows; the unique count is separate. Preserve all originals.
5. Export the normalized JSON report, flags, tool build SHA and its exit code as minimal evidence. Labels and archived hashes may still identify a node or low-entropy identifier. Use only synthetic inputs for shareable exercises. `--limit 0` suppresses timeline rows, not verification. Default display limit is 100; diagnostic and missing-ID samples are capped at 100 each. Full scan memory scales with matching unique IDs, expected IDs and segment names; rows are read with a 64 KiB bound.

| Exit | Meaning |
| --- | --- |
| 0 | Matching records; inputs readable; no observed gap or damaged record. Replays alone are informational. |
| 1 | Readable inputs, zero matches, no detected integrity problems. |
| 3 | Damaged/torn/unsupported input, an interior missing segment, or missing expected IDs. Good rows are still returned. |
| 4 | Missing/unreadable volume, file or expected-ID manifest; readable inputs are reported when available. An empty directory with no recognizable archive files is a missing archive. |
| 64 | Invalid command options or UTC interval. |

UTC accepts Unix milliseconds or UTC ISO dates `YYYY-MM-DDTHH:MM:SS[.sss]Z` (1970 onward). The inspector does not modify input, truncate incomplete rows, acquire writer locks or export raw rejected text. Standalone JSONL uses the same newline-commit boundary as archive segments.

## Built-in latency, flap, and anomaly flags

`pm-archive-inspect` integrates the former checkpoint waterfall and anomaly analysis flags directly (`pm-archive-inspect --help`):

- `--format json|text` (defaults to `json`).
- `--stage-stats`, `--state-flaps`, `--anomalies`, and `--waterfall-by request_id|job_id|node_id|task_id|submission_id|outbox_key` (optionally with `--only-anomalies`).
- `--fail-on-critical`: enables anomaly checks and exits `2` when critical findings are present (or `3` for an unknown verdict on matching input).

On `contracts/events/legacy.jsonl`, `pm-archive-inspect --file legacy=contracts/events/legacy.jsonl --task-id task-1 --format json` maps the `pm.checkpoint.v1` record to `legacy.checkpoint` with integer duration (`4` ms) and `stored_ms: null` (ordering by `source_ms`), exiting `0`.

## Contract and capacity tests

Run from the repository root (`pm-tools` retired its legacy archive-inspection integration suite in `#1043`; see [NATIVE_PG_TESTS.md](NATIVE_PG_TESTS.md#retired-transition-harness-1043)):

```sh
cargo test --locked --manifest-path rust/Cargo.toml -p pm-host archive
cargo test --locked --manifest-path rust/Cargo.toml -p pm-domain checkpoint
```
