# Node event archive

`pm-host` can archive its existing checkpoint stream to a local Unix filesystem while keeping its previous file or stderr output. Set `PROOFMESH_ARCHIVE_DIR` to a dedicated directory on a persistent volume. The variable is unset by default. `PROOFMESH_CHECKPOINT_LOG` and `PROOFMESH_CHECKPOINT_LOG_PATH` independently control the legacy sink. The archive does not send data over the network. An explicit archive configuration that cannot open or lock the directory fails Host startup.

| Producer | Suggested host directory | Container mount | Integration |
| --- | --- | --- | --- |
| Host | `/var/lib/proofmesh/archive/host` | `/var/lib/proofmesh/archive` | Set `PROOFMESH_ARCHIVE_DIR` to the mount path. |
| Worker | `/var/lib/proofmesh/archive/worker-<instance>` | `/var/lib/proofmesh/archive` | Allocate one volume per writer. Worker emission is a separate integration. |
| Gateway | `/var/lib/proofmesh/archive/gateway` | `/var/lib/proofmesh/archive` | Allocate a separate volume. Gateway emission and the transaction outbox are separate integrations. |

Create each directory for its service UID with mode `0700`. New files have mode `0600`. Use a local durable filesystem that supports `flock`, same-directory rename, directory fsync, and non-sparse writable allocation. Choose a dedicated directory outside the legacy log path, and grant read access only to the offline operator. A nonblocking kernel lock prevents concurrent writers and is released when the process exits, including SIGKILL. A replacement container uses the same UID and volume.

## Write and recovery semantics

`pm_host::archive::Archive::append` accepts a single F1 input row. The reader validates and normalizes it, stamps the node's own Unix UTC milliseconds and retains the stable `event_id`. Unknown or malformed inputs return an error. F1 requires a valid source time; very late or future source times never control deletion. A backward clock adjustment clamps the new persistence stamp to the active high watermark. Local civil time and daylight saving do not participate. Retention assumes the node UTC clock is trustworthy; a false forward step beyond the retention period can trigger cleanup.

The active file is `segment-<sequence>.open`. A full UTC hour boundary or an append beyond 16 MiB seals it by atomic rename to `segment-<sequence>-<first_stored_ms>-<latest_stored_ms>.jsonl`. Times bound records in the segment; sequence numbers preserve segment order across restarts. Every successful ordinary write syncs its newline-terminated record. Segment creation and rename also sync the directory. On restart, complete active rows survive, and an incomplete trailing line is reported by sequence, byte offset and length before truncation. A malformed *complete* line stops recovery for inspection. An append that cannot be confirmed returns an error; retries use the same stable event ID.

The Host runs maintenance immediately and every 60 seconds while running. It protects the active segment and only removes sealed segments whose newest storage time is at least 24 hours plus five minutes old. An older row can stay longer while its segment contains newer rows. Under normal hourly rotation, a newly eligible sealed segment is removed on the next tick, within 60 seconds. Maintenance resumes after restart. Failed I/O, scheduler delays and a stopped writer may extend retention. No cleanup deletes in-window records to regain capacity.

## Capacity and emergency records

`PROOFMESH_ARCHIVE_BUDGET_BYTES` defaults to 4 GiB for Host data plus reserve, and must exceed the 16 MiB segment plus the 2 MiB reserve. Size the volume for peak **normalized bytes/second** times `(86,400 + 300 + 3,600 + 60)` seconds, plus one 16 MiB active segment, 2 MiB of emergency slots, filesystem metadata and operational headroom (for example 25%). Check that expected input stays below the configured logical budget for that period. Keep space available for the filesystem journal and CoW allocations. The Host warns at 90% of the logical budget and during maintenance at 10% or less physical free blocks.

A full logical budget, `ENOSPC`, or `EDQUOT` returns `Dropped` for diagnostic and metric records, with process-local cumulative count and first/last persistence times on stderr. Monitor the service journal independently of the archive volume; a process restart starts a new counter interval. Durable state events take the separately preallocated `state.reserve` channel. Each of its 1,024 slots contains a commit byte and space for a normalized F1 row. The payload and LF are written and synced before setting and syncing commit byte `1`. `Reserved` means the slot is confirmed on disk. Maintenance copies it into a synced segment before clearing the slot. A crash between those operations permits duplicate copies of the same ID. A full reserve or failed reserve sync returns an error: the state producer must retain its pending event and retry, and must not acknowledge delivery. This API does not implement a business transaction outbox. Host checkpoint events are diagnostic.

## Offline inspection and rollback

Stop the writer or inspect a consistent read-only snapshot. Parse each complete LF-delimited F1 row in the sealed files and active file, sort by `stored_ms` and sequence as appropriate, and deduplicate by `event_id`. Never parse or emit a partial tail. Include committed emergency slots when checking for gaps. This example prints only their IDs from a stopped writer's archive:

```sh
python3 - "$PROOFMESH_ARCHIVE_DIR" <<'PY'
import json, pathlib, sys
with (pathlib.Path(sys.argv[1]) / 'state.reserve').open('rb') as f:
    while slot := f.read(2048):
        assert len(slot) == 2048
        if slot[0] == 1:
            print(json.loads(slot[1:].split(b'\n', 1)[0])['event_id'])
PY
```

To stop cleanup and roll back, remove `PROOFMESH_ARCHIVE_DIR`, configure the previous checkpoint sink as needed and restart the Host. Preserve the entire volume, including `.open`, the reserve and any repair evidence, for reconciliation.

## Synthetic evidence

Run from the repository root. All test volumes are temporary. No command fills a real filesystem.

```sh
cargo test --locked --manifest-path rust/Cargo.toml -p pm-host archive -- --nocapture
python3 scripts/check_archive_container.py --image docker.io/library/debian:trixie
```

The first command checks a real SIGKILL and tail recovery, interprocess exclusion, byte and UTC-hour rotation, backward clocks, the 23:59:59 / 24:00:00 / grace boundaries, explicit loss intervals and bounded state reserve replay. The controlled clock test writes 1,501 individual minute markers and compares all 1,440 IDs in the final rolling day. The container smoke test uses an already installed compatible image and two `--network=none` containers sharing a temporary bind-mounted directory. It kills the first after two durable records and a 14-byte torn tail, recreates the writer, and verifies IDs 1, 2 and 3 after one new append. A real 25-hour staging soak remains a separate acceptance gate.
