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

## 25-hour synthetic exercise

`cargo test --locked --manifest-path rust/Cargo.toml -p pm-tools --test archive_inspect` invokes the production CLI on temporary fixtures. A complete series has 1,500 minute markers, 25 numbered segments and 1,440 unique IDs in the last 24 hours (exit 0). Removing segment 10 drops 60 expected IDs; replaying a retained event through the emergency reserve adds one duplicate. An invalid line, unknown schema and torn tail add one finding each. The CLI reports 1,380 unique IDs, the exact 60 missing IDs, gap `[10,10]`, and exits 3. The same suite verifies a missing volume (4) and zero matches (1). Files are local and the binary contains no network client. These fixtures exercise the F1/F2 record contract; no staging run or production outbox delivery is implied.

## Legacy comparison and rollback

The old `scripts/checkpoint_inspector.py` requires repeatable `--file`, defaults `--trace-by` to `request_id` (also accepts job/node/task/submission/outbox), and uses `--trace-id` to filter grouped waterfalls. `--only-anomalies`, `--max-waterfalls` and `--json-out` control reporting. P0/P1 findings, broken hops or state flaps yield exit 2; normal completion yields 0. These severity codes differ from archive integrity codes. Keep this reader for historical anomaly/latency analysis. On `contracts/events/legacy.jsonl` both tools match one `task-1` record and exit 0; the original reports `worker.heartbeat.send`, 3.5 ms, while F1 maps it to `legacy.checkpoint`, integer duration 4 ms, with unknown storage time. Repeat either query on an immutable export to compare.
