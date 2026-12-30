# Internal closure verification (experimental)

The default is off. The normal trusted L1 service still checks the standalone
merged source. The optional Linux closure service additionally verifies a
generated import-only consumer before that preflight. It does not mark any
node verified, credit a contributor, publish a certificate or authorize an
official submission. The FULL fact records the two request IDs, plan digest,
ordered artifact digest and digest of the authenticated closure receipt.

## Boundaries

The Host uses the terminal graph already read by the merge reconciler. An
eligible node has a current positive L1 or GLUE verification run that counts toward the outcome in its lease,
a version and the recorded verified body or glue. DRAFT and FULL records do
not qualify. The request commits to that entire snapshot. Original L1 source
bytes and historical HMACs cannot be reconstructed from the verification
rows. The closure service rechecks generated code in its own environment.
An object or a run ID alone cannot authorize publication.

The topology is task-local. A prerequisite that is also a shared child has
one binder. Each node exports a conditional declaration and a closureResult
that explicitly applies the already closed prerequisites. The root consumer
imports one module. The imported ancestry is visible to Lean, so all of it is
in scope. There is no public arbitrary-module import API, cross-project
registry or binary distribution. Open subgraphs are not scheduled yet.
No independent static extension inventory is supported by this lane. Use
only an immutable, admitted project. The existing full preflight still incurs
its own compile cost. The timing for the closure stream is not a speedup
claim for the complete merge.

Only the single-file path uses this gate. Existing multi-file promotion
rules still apply, including when the merged Lean source exceeds 2 MiB.
Check the separate closure limits before enabling this lane. Each reachable
node counts once toward the 256 modules, including the root. A nonempty
shared prelude uses one additional slot. The import-only consumer uses none.
The compact closure JSON must fit in 2 MiB. If either assembly limit is
exceeded, the Host preserves the current single-file state and logs an
error on subsequent sweeps. It cannot publish FULL or promote the task
on that basis. Other eligible tasks can still progress. The Verifier also
limits the entire encoded HTTP payload, including JSON escaping, to 2.5 MiB.

Before either success or rejection the Host locks retry state, nodes,
edges and the task, then reloads the bounded snapshot. A concurrent
promotion or stale snapshot cancels the write.
A version, evidence, body, graph or environment change
invalidates the old request. A missing or corrupt object fails closed.
The worker queue applies its existing retries. After three unsuccessful
closure requests the Host stops issuing new IDs for that generation.
The existing task_merge_retries row persists the FULL attempt and next poll
time across restarts. Closure polling replays deterministic IDs without
advancing the FULL attempt. Pending jobs wait at least one second, while
transport failures and exhausted closure requests wait one minute.
If the Verifier retains all three failed receipts, polling replays those
failures and no new job is queued. After fixing the cause, a new frozen
generation (for example a new verification run or a changed baseline)
produces fresh IDs. Never discard retained receipts to force a retry.
A missing status (HTTP 404) causes the Host to enqueue the same request ID
again. If a queue evicts signed results under pressure, even a completed
job can run twice. Retain signed results across restarts and allow time
for the Host to poll every pending task, including the closure check it
repeats while waiting for the independent preflight.
Unavailable evidence leaves the task in its prior state.
Do not enable against an unsupported fleet.

## Merge polling

With the closure gate on or off, each Host advances one candidate per
sweep in round-robin order. The normal interval is five seconds. After
enqueueing a job the Host releases the merge lock and checks again after
one second. A pending result on that sweep gets one more early check.
For a single slow job with short RPCs this gives checks near 1, 2, 5 and
10 seconds after enqueue. A successful write also prompts one early
sweep for the next candidate. An empty sweep, a busy lock or an error
ends early polling. The persisted generation and retry deadline still
gate every request.

The timer applies to the whole sweep loop. Other candidates, verifier
latency or a competing replica can change when a given task is checked.
Under steady progress a Host may advance about one candidate per second.
Compare both settings with the same polling schedule when evaluating
cache reuse. A warm closure still checks its artifacts and consumer and
still requires a separate whole-source preflight.

## Isolated test

From the Host root, with Docker's postgres:16 image already present, cached
Cargo dependencies, Python 3.11+, matching Verifier binaries and Lean 4.36.0,
run the following. This starts two loopback servers and workers with ephemeral
credentials and a disposable PostgreSQL container. The workers require
external isolation or working bubblewrap in auto mode. No existing DB is used.

```sh
python3 tests/closure_e2e.py "$VERIFIER_BIN_DIR" "$LEAN_BIN_DIR"
```

The fixture seeds synthetic successful L1/GLUE rows. The script runs the
database regressions first, then sets `PM_TEST_CLOSURE_E2E=1` to compile
the live tests. Ordinary `--all-features` runs need no live fixture.
A single leaf and a diamond with a shared child
each require real Host reconciliation, two HTTP queues, trusted receipts
and exactly one FULL publication. The script checks for five private
artifacts so an empty test selection fails. It then drives MCP decomposition
and checks that two fully auto-closed roots produce two additional private
artifacts and independent FULL rows without changing contributor attribution.
To export a parameterized
diamond for the Verifier cache benchmark, use the following.

```sh
PM_CLOSURE_EXPORT=/tmp/diamond.json cargo test --manifest-path rust/Cargo.toml -p pm-service --lib closure_protocol
```

## Coordination and rollback

Keep a dedicated data-only server for lean4:closure-v1. The Host opt-in is
PM_ENABLE_CLOSURE_V1=1 with PM_CLOSURE_ prefixed URL, SUBMIT_TOKEN,
RECEIPT_KEY, WORKER_ID, ENVIRONMENT, TOOLCHAIN, LAKE_MANIFEST_SHA256 and
PROJECT_REVISION. Require an exact trusted worker and separate credentials.
The configuration is operator-only. Never give the submitter control of
the project, cache or executable paths. The service is intentionally absent
from draft, participant and contribution routing.

Wait for the Host to finish the independent FULL write for outstanding
jobs before changing PM_CLOSURE_WORKER_ID or PM_CLOSURE_RECEIPT_KEY.
An empty worker queue is insufficient. Changing either setting preserves
the closure request ID. The new configuration rejects a receipt signed by
the previous key or bound to the previous worker. For unresolved tasks,
use a new frozen generation after both services agree on the trust settings.

Disable the Host flag and restart the test process before draining or rolling
back the dedicated Verifier. No schema migration or bundle pin change is
required. Previously published full preflights remain subject to the
existing review and revocation workflow.
