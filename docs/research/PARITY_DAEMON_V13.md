# E5 unattended research campaign daemon v1.3 (`pm-parity-daemon`) + five-kit snapshot refresh (#725 R5-6)

Status: implemented in `rust/crates/pm-parity-daemon` (new crate) with the five-kit
Toolkit Schema v2 snapshot refresh and health check in `pm-service`.  This work is
physically disjoint from R5-5 (`pm-parity-lab` v1.2): no file under
`rust/crates/pm-parity-lab/` is modified here, so both PRs can merge in either order.

## 1. What the daemon is

`pm-parity-daemon` is a thin, deterministic scheduling layer on top of the existing
offline research engine and the shared failure ledger:

- **queue** — a campaign spec lists independent research tasks (shift regime,
  parity class, candidate family, representation kind, target problem, ledger
  query, and `pm-parity-lab` subtasks);
- **barrier pre-flight** — before every task the daemon calls the shared
  `pm-barrier-ledger::check_route_barriers`; a `FALSE`/`BARRIER` hit records the
  skip reason, persists it, and never runs a subtask of that task;
- **research subtasks** — probe (`run_probe_with_source`), frozen holdout
  (`FrozenHoldout` + `DataSplit::Holdout`, or the real search → freeze → holdout
  bridge `run_bridged_experiment_with_candidates`), engine v1.1 inequality chain
  (`search_best_inequality_chain`) and dual-representation audit
  (`evaluate_dual_representations`);
- **atomic checkpoints** — after every completed subtask `checkpoint.json` is
  rewritten via temporary sibling + `fsync` + rename and is self-verifying
  (SHA-256 of the canonical payload); `resume-campaign` never recomputes a
  completed subtask and fails closed on tampered/truncated state;
- **resource circuit breakers** — `--max-seconds`, cumulative candidate-count
  budget, and `--max-memory-mb` RSS watermark; any breach stops gracefully and
  writes the checkpoint;
- **zero self-promotion** — completed tasks produce request packets compatible
  with the MCP `validate_parity_promotion` input (`requires_reflector_signoff:
  true`, `promoted: false`); the daemon never promotes, approves or merges.

The daemon depends only on `pm-parity-lab`, `pm-barrier-ledger`, `serde`,
`serde_json` and `sha2`.  It has no network, database, Python or `pm-service`
coupling.  The promotion-gate preview uses exactly the lexer/parser/evaluator
shared with the MCP tool (`parse_promotion_candidate` +
`evaluate_promotion_candidate`), so request packets and gate previews cannot
drift from `validate_parity_promotion`.

## 2. CLI

```text
pm-parity-daemon run-campaign --spec <campaign.json> --state-dir <dir> \
    --max-seconds <sec> --max-memory-mb <mb>
pm-parity-daemon resume-campaign --state-dir <dir>
```

- Exit `0`: campaign completed **or** stopped gracefully by a circuit breaker
  (the JSON summary printed to stdout carries the exact `status`).
- Exit `1`: fatal error (invalid spec, missing/tampered checkpoint, I/O).
- Exit `2`: invalid command line.
- `run-campaign` refuses a non-empty state directory; use `resume-campaign` for
  an existing campaign.  The normalized campaign spec is copied into the state
  directory as `campaign_spec.json` and pinned by digest in the checkpoint.
- `--max-seconds` and `--max-memory-mb` are per-invocation guards and are
  re-armed from the persisted checkpoint on `resume-campaign`.  The candidate
  budget is cumulative across resumes.  `0` for either guard halts before the
  first subtask (used by the deterministic breaker tests).

### 2.1 Campaign spec

```json
{
  "schema_version": 1,
  "campaign_id": "r5-e5-demo-campaign",
  "description": "optional free text",
  "candidate_budget": 40,
  "tasks": [
    {
      "task_id": "demo-probe-1e7",
      "title": "optional title",
      "family_id": "parity725-demo-reflect",
      "candidate_id": "parity725-demo-reflect-candidate",
      "parity_class": "breaks_reflected_hN",
      "shift_regime": "reflected_all_even_N",
      "representation_kind": "dirichlet_conv",
      "target_problem": "finite arithmetic diagnostic for a campaign queue item",
      "route_description": "finite arithmetic diagnostic for a campaign queue item",
      "barrier_query": "optional explicit ledger query",
      "missing_inputs": [
        {"text": "Classical Finset cardinality lemma", "tier": "R0_classical_established", "isolated": false}
      ],
      "lean_reduction_skeleton": "optional Lean skeleton text",
      "subtasks": [
        {
          "subtask_id": "probe-1e7",
          "kind": "probe",
          "candidate_path": "…/probe_reflection_1e7.v02.json",
          "max_n": 10000004,
          "timeout_secs": 300,
          "candidate_cost": 3
        }
      ]
    }
  ]
}
```

Validation fails fast before any compute: schema version, identifier syntax
(`[A-Za-z0-9_.-]`, ≤128 bytes, first alphanumeric), unique task / family /
candidate / subtask ids, known parity classes / shift regimes / representation
kinds, non-empty `missing_inputs[].text` with known tiers and the R2-only
`isolated` rule, no local filesystem paths in `route_description`,
`lean_reduction_skeleton` or `missing_inputs[].text`, and per-kind checks
(known bridge candidate ids, 64-hex frozen manifest entries, known v1.1 rule
labels, bounds on `max_n`, `max_depth`, `node_budget`).

Subtasks (all map one-to-one onto a public `pm-parity-lab` function):

| `kind` | fields | `pm-parity-lab` entry point |
| --- | --- | --- |
| `probe` | `candidate_path`, `max_n`, optional `timeout_secs` | `probes::load_candidate_file` + `probes::run_probe_with_source(DataSplit::Explore)` |
| `holdout` `mode=bridge` | optional `candidate_ids` (subset of `probe_bridge::default_candidates()`), optional `timeout_secs` | `probe_bridge::run_bridged_experiment_with_candidates` (internal search → freeze → holdout) |
| `holdout` `mode=frozen_probe` | `candidate_path`, `frozen_manifest` (lowercase SHA-256 list), `max_n` | `calibration::FrozenHoldout` + `validate_split_config(DataSplit::Holdout, …)` + `run_probe_with_source(DataSplit::Holdout)` |
| `inequality_chain` | `target` (`name`, `theta`, `log_power`, optional `required_theta` / `required_log_power` as exact rationals), optional `rules` (v1.1 labels, default all 30), `max_depth` (default 2), `node_budget` (default 4096) | `ineq_tracker::search_best_inequality_chain` |
| `dual_rep` | `fixture_path`, optional `target_domain` | `dual_rep::DualRepFixture::from_json` + `dual_rep::evaluate_dual_representations` |

Each subtask declares a `candidate_cost` (default 1).  It is charged only when
the subtask completes and is persisted with the subtask, so resume never
double-charges.  A subtask that returns a non-timeout `LabError` marks the
subtask and its task `failed`; the daemon records the error and continues with
the next task without producing a request packet for the failed task.  A
campaign that had failed tasks still finishes with `status=completed`; the
failure counts and task states are explicit in the report and checkpoint.

## 3. Barrier pre-flight and circuit break

The pre-flight query is the task's `barrier_query` when present, otherwise
`route_description + target_problem + candidate_id`; the shared ledger query is
also scoped by `family_id`, `parity_class`, `shift_regime` and the
`missing_inputs` texts.  The daemon calls
`check_route_barriers(query, default_failure_ledger())`, stores the full report
in `tasks/<task>/barrier.json`, persists the red flag and hit ids in the
checkpoint, and appends `barrier_check` and `task_skipped_barrier` events.

On a red flag the task becomes `barrier_skipped`; **no subtask is started and no
candidate budget is charged**, and no promotion request is written.  The rest of
the queue continues.  The skip event records `circuit_breaker: true` and
`ran_any_subtask: false`.

## 4. Checkpoint, truncation and resume

`checkpoint.json` is a sealed envelope:

```json
{
  "schema_version": 1,
  "sha256": "<SHA-256 of the canonical JSON of payload>",
  "payload": {
    "schema_version": 1,
    "campaign_id": "…",
    "spec_sha256": "…",
    "limits": {"max_seconds": 300, "max_memory_mb": 2048},
    "status": "in_progress | completed | time_budget_exhausted | memory_watermark_exceeded | candidate_budget_exhausted",
    "stop_reason": null,
    "run_count": 1,
    "candidate_budget": 40,
    "candidate_cost_spent": 16,
    "peak_memory_mb": 37,
    "tasks": [
      {
        "task_id": "…",
        "state": "pending | in_progress | completed | failed | barrier_skipped",
        "barrier": {"red_flag": false, "hit_ids": [], "hit_status_classes": [], "report_rel_path": "tasks/…/barrier.json", "ledger_pinned_commit": "…", "ledger_snapshot_sha256": "…"},
        "subtasks": [
          {"subtask_id": "…", "kind": "probe", "state": "completed", "candidate_cost": 3, "result_rel_path": "…", "result_sha256": "…", "summary": {…}}
        ],
        "request_rel_path": "requests/…json",
        "task_summary_rel_path": "tasks/…/task_summary.json",
        "config_sha256": "…", "source_sha256": "…", "report_sha256": "…"
      }
    ]
  }
}
```

Write protocol: temporary sibling `.<name>.tmp-<pid>` → write → `sync_all` →
rename.  The envelope digest is computed over the canonical JSON (recursively
sorted object keys) of `payload`, so formatting changes are harmless but any
semantic edit fails closed.  `resume-campaign` verifies the envelope digest, the
stored spec digest, and the task/subtask shape against the spec before doing any
work.  A result file is written before the subtask is marked completed; if the
process dies between the two, only that unfinished subtask is recomputed.

Resume semantics:

- terminal tasks (`completed`, `barrier_skipped`, `failed`) are skipped with a
  `task_resumed_skip_terminal` event;
- checkpointed subtasks are skipped with a `subtask_resumed_skip` event
  (`recomputed: false`) and their result files are neither rewritten nor
  re-hashed;
- a task whose subtasks are all completed but which was not yet finalized
  (crash window before the task checkpoint) is finalized without recomputing;
- a campaign already marked `completed` is a verified no-op apart from
  refreshing the report and hash manifest;
- candidate spend, barrier results, request paths and digests are loaded from
  the checkpoint, never recomputed from scratch.

## 5. Resource circuit breakers

Checked before every task and every not-yet-completed subtask:

1. **wall clock** — `Instant` deadline from `--max-seconds`; the remaining time
   is passed to `pm-parity-lab` as a `Deadline`, so an in-flight probe/holdout
   stops at the next check and the subtask is left uncompleted for resume;
2. **memory watermark** — current RSS/working set is sampled through
   `GetProcessMemoryInfo` (Windows) or `/proc/self/status` (Linux); peak memory
   (`PeakWorkingSetSize` / `VmHWM`) is persisted in every checkpoint and
   reported.  A zero limit always triggers;
3. **candidate budget** — cumulative spend + next `candidate_cost` must not
   exceed the spec's `candidate_budget`.

On a breach the daemon sets `status`/`stop_reason` to `time_budget_exhausted`,
`memory_watermark_exceeded` or `candidate_budget_exhausted`, appends a
`stop_triggered` event, writes the checkpoint, refreshes the report and hash
manifest, and exits `0`.  No completed subtask is rolled back.

## 6. Sign-off-only promotion requests

For every completed task (never for barrier-skipped, failed or pending tasks)
the daemon writes `requests/<candidate_id>.json`:

```json
{
  "candidate_id": "parity725-demo-reflect-candidate",
  "family_id": "parity725-demo-reflect",
  "parity_class": "breaks_reflected_hN",
  "shift_regime": "reflected_all_even_N",
  "representation_kind": "dirichlet_conv",
  "source_sha256": "…",
  "config_sha256": "…",
  "report_sha256": "…",
  "lean_reduction_skeleton": "…",
  "route_description": "…",
  "missing_inputs": [{"text": "…", "tier": "R0_classical_established", "isolated": false}],
  "requires_reflector_signoff": true,
  "promoted": false,
  "promotion_status": "requires_reflector_signoff",
  "campaign_id": "…",
  "task_id": "…",
  "daemon_version": "1.3.0"
}
```

Digest semantics:

- `config_sha256` — canonical SHA-256 of the daemon/task configuration view
  (campaign id, candidate budget, full task spec);
- `source_sha256` — canonical SHA-256 of `tasks/<task>/evidence.json` (task
  metadata, barrier provenance, subtask summaries and result digests);
- `report_sha256` — canonical SHA-256 of `tasks/<task>/task_summary.json`
  **excluding** its own `report_sha256` field (which includes the gate preview
  and the raw result digests).

The daemon parses its own draft packet with `parse_promotion_candidate`,
evaluates it with `evaluate_promotion_candidate(active_task_family_ids = {})`
and stores the result as `gate_preview` in the task report, then repeats the
parse/evaluate on the final packet after the report digest is fixed and fails
closed if the outcome changed.  A blocked preview (for example
`parity_blind_candidate`) is still only a request with `promoted: false`; the
daemon never applies the gate.  The report and checkpoint both record
`promoted = 0`; no `promotions/` directory, auto-merge, approval or
self-certification exists.

`tasks/<task>/evidence.json` (canonical source), `tasks/<task>/task_summary.json`
(task report) and `requests/<candidate>.json` are written before the task is
marked completed in the checkpoint.  `CAMPAIGN_REPORT.md`, `hashes.txt` and
`campaign_events.jsonl` are regenerated/appended on every invocation;
`hashes.txt` is a sorted `sha256sum`-compatible manifest over the stored spec,
checkpoint, event log, report, task artifacts and request packets.

## 7. Test coverage

`cargo test -p pm-parity-daemon`:

- library unit tests (6): canonical JSON stability, atomic replacement,
  checkpoint tamper detection, status predicates, memory sampler invariants;
- `tests/campaign_resilience.rs` (5):
  1. `normal_multi_task_campaign_runs_all_subtask_kinds_and_never_promotes` —
     probe, frozen holdout, bridge holdout, v1.1 inequality chain and dual-rep
     in a two-task campaign; asserts raw `pm-parity-lab` evidence, digest
     separateness, request packets, report redline, hash manifest;
  2. `barrier_ledger_hit_skips_task_without_running_any_subtask` — explicit
     `F-SN-010` hit: task skipped, no subtask/request, zero budget charged, rest
     of the queue completes;
  3. `mid_run_truncation_then_resume_is_idempotent` — spawns the real CLI,
     kills it after the fast dual-rep subtask while the N=1e7 probe is in
     flight, resumes in-process; asserts the completed result's SHA-256 and
     mtime are unchanged, exactly one completion across the campaign, no second
     start, and the N=1e7 probe report has six real rows;
  4. `budget_circuit_breakers_stop_gracefully_and_persist_a_verifiable_checkpoint`
     — candidate-count stop and resume under the same budget, memory limit 0,
     time limit 0; every checkpoint verifies and every hash manifest checks;
  5. `zero_false_promotion_redline_holds_even_when_the_gate_preview_blocks` —
     a `parity_blind` task passes the ledger pre-flight but is blocked by the
     gate preview (`parity_blind_candidate`); it still only yields a
     `requires_reflector_signoff=true`, `promoted=false` request whose preview
     matches the shared ledger evaluation; promoted count is 0.

`cargo test -p pm-service --test toolkit_snapshot_five_kits` covers the five-kit
snapshot fixture; `examples/toolkit_snapshot_health.rs` performs the full
snapshot health check; `scripts/refresh_toolkit_snapshot_5kits.sh` chains
fetch → shard check → snapshot → health.

## 8. Real local demo evidence (R5-6)

Artifacts are stored under `scratch/dsh_725_round5_results/` with the
`r5_campaign_*` prefix (spec, run/resume logs, truncation checkpoint snapshot and
observation, final report, final state copy, performance summary, hash manifest,
request packets).  The demo spec is `r5_campaign_spec.json`.

| item | value |
| --- | --- |
| campaign | `r5-e5-demo-campaign`, 5 tasks / 9 subtasks planned |
| task families | reflected (`reflected_all_even_N`), fixed-shift (`fixed_h`, gate uniformity warning), averaged-shift (`averaged_h`), sparse-N (`sparse_N`), plus one retired barrier route |
| subtasks executed | 1 N=1e7 probe sample (six real rows at 9,999,994 … 10,000,004), frozen holdout probe, two-candidate bridge holdout, two v1.1 inequality chains, three dual-representation audits |
| real N=1e7 probe | `goldbach-reflection-1e7-sample`, verdict `negative_finding`, report SHA-256 in `r5_campaign_summary.json` |
| tasks completed / barrier-skipped / failed | 4 / 1 / 0 |
| barrier-skipped task | `demo-barrier-blocked` hit `F-SN-010` (BARRIER), `F-EXP-119` (BARRIER), `F-EXP-136` (FALSE), `F-SN-075` (FALSE); no subtask ran |
| candidate budget | 16 / 40 spent |
| promotion requests | 4 (`requires_reflector_signoff=true`, `promoted=false` on all); daemon promoted count 0 |
| hash manifest | 30 entries, all verified |
| truncation drill | real process killed while the N=1e7 probe was in flight; checkpoint at kill: task `in_progress`, `dual-first` completed, N=1e7 pending |
| resume | `resume-campaign` exit 0; skips `dual-first` without recomputation (SHA-256 and mtime unchanged); completes all remaining subtasks |
| real peak memory | 36 MiB in the resume/final run (8 MiB in the truncated first run), measured by `GetProcessMemoryInfo` PeakWorkingSetSize |
| checkpoint seals | truncation checkpoint `e101e919f26eec900f673ab85409636ce77783d8a4b45f262a29fa8ce17d6b81`, final checkpoint `da2be5851b5058d65fb9c36bb22cd89002ea19ce502bddefa213b4f5f899bb31` (see observation and summary JSON) |

## 9. Five-kit toolkit snapshot refresh

Toolkit `main` at the time of this round includes #777, #780, #781, #786 and
#787.  PR #787 merged at `737ed3e15f600440ed43614d4f14a17a5c1504f1` (on top of
#786 `d1674c6dd941efd73fe50ece6291f0e8b1fd0d70`); the previous `d1674c6` lacks
`HeathBrownIdentityKitCore` and must not be used for the five-kit snapshot.
The refreshed snapshot and health evidence are:

- `r5_5kits_snapshot_catalog.json` — 1181 entries (554 kit / 413 barrier / 214
  literature), revision `737ed3e15f600440ed43614d4f14a17a5c1504f1`, Schema v2,
  SHA-256 `200e1c32dacc1526cc4dab6867ade3c803fa76a9571ab00816b6e05359d54ac7`,
  generated by `pm-service --example toolkit_snapshot` from the toolkit checkout;
- `r5_5kits_snapshot_health.json` — `toolkit_snapshot_health` report:
  - 5/5 exact-id hits with `only_importable=true`, each ranked first:
    `VaughanHeathBrownKitCore` (`verify`, 15 symbols),
    `LargeSieveDispersionKitCore` (`harmonic`, 12),
    `ReflectedCorrelationKitCore` (`explicit-bounds`, 33),
    `HeathBrownIdentityKitCore` (`sieve-linnik`, 7),
    `VaughanLargeSieveBridgeKitCore` (`harmonic`, 25);
  - querying `VaughanHeathBrownKitCore` additionally returns
    `HeathBrownIdentityKitCore` and querying `LargeSieveDispersionKitCore`
    additionally returns `VaughanLargeSieveBridgeKitCore` because the dependent
    kits import the base kit.  Those are importable kits, not leaks; the health
    checker therefore requires exactly one exact-id row ranked first (not a
    total of one row) and verifies every returned row is a kit with
    `reuse_mode ∈ {reference_or_request_import, direct_import}`;
  - broad `only_importable=true` queries (Vaughan, sieve, reflected, parity,
    Mobius, zeta, HeathBrown, dispersion) return kits only with zero
    `research_reference` / `literature_caveated` / `barrier_warning` rows
    (leakage total 0); unfiltered queries do return barrier/literature rows, so
    the filter is exercised;
  - `assertions.ok=true`, `failures=[]`.

## 10. Local validation

The local Windows GNU toolchain run uses `rust-lld` as the linker and
`CARGO_TARGET_DIR=D:\哥德巴赫\scratch\r5_target_e5` (logs in
`scratch/dsh_725_round5_results/r5_campaign_*`):

```sh
cargo +stable-x86_64-pc-windows-gnu fmt --all -- --check
cargo +stable-x86_64-pc-windows-gnu clippy --workspace --all-targets --offline -- -D warnings
cargo +stable-x86_64-pc-windows-gnu test --offline --locked -p pm-parity-daemon
cargo +stable-x86_64-pc-windows-gnu test --offline --locked -p pm-service --test toolkit_snapshot_five_kits
cargo +stable-x86_64-pc-windows-gnu check --workspace --all-targets --offline
```

Remote CI (`ci.yml`/`ci-rust.yml`) runs the same workspace formatting, clippy,
tests and the five-kit fixture test.  The full toolkit checkout is not required
in CI; the committed five-kit fixture pins the real `737ed3e` metadata.

Local run results (2026-12-15, Windows GNU `stable-x86_64-pc-windows-gnu`
1.100.1, `rust-lld`, offline): `fmt --all -- --check` exit 0;
`clippy --workspace --all-targets --offline --locked -- -D warnings` exit 0;
`test -p pm-parity-daemon` 6 unit + 5 integration tests passed;
`test -p pm-service --test toolkit_snapshot_five_kits` 1 passed;
`check --workspace --all-targets` exit 0.  Logs are stored with the
`r5_campaign_*` prefix in `scratch/dsh_725_round5_results/` (fmt, clippy,
daemon tests, five-kit test, workspace check).

## 11. Notes and limitations

- The candidate budget counts the spec-declared `candidate_cost` units of
  completed subtasks; it is a scheduling budget, not a statistical measure.
- `gate_preview` is advisory evidence for a reflector; it is not an approval and
  is never treated as one.  Active-family duplicate checks are evaluated with an
  empty active set; a real promoter must rerun `validate_parity_promotion` with
  the live active families.
- Memory sampling falls back to `(0, 0)` on platforms other than Windows and
  Linux; only the explicit zero watermark then triggers.  Windows and Linux
  report real working-set and peak values.
- The daemon does not retry failed subtasks; it records the error and moves on.
  Time-budget interruptions leave the subtask pending so `resume-campaign` can
  retry it.
