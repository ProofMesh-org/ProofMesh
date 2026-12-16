# Gap-Driven Experiment D: Cross-Family Campaign, Clean mod-5 Symmetry and Resource Accounting

Task: ProofMesh #725, Round 6, R6-4. Campaign engine: `pm-parity-daemon`
`gap_campaign` v1.0.0 (daemon v1.3.0, `pm-parity-lab` engine v1.2.0, anti-cheat
v1.0.0), branch `feat/parity-lab-r6-gap-driven-exp-d`, based on
`proofmesh/dev` (`f318e65`).

Scope and research boundary: everything below is research evidence produced by
the offline, pure-Rust parity daemon. It makes no formal proof claim, imports
no Lean code, changes no toolkit catalog entry and promotes nothing. A
positive count of zero is reported as zero; the champion's large-scale check
is reported as not confirmed. No candidate is auto-promoted, approved or
merged.

## 1. Gap inputs

`run-gap-campaign` reads `gap_spec.json` from the results directory (or an
explicit `--gap-spec PATH`). The spec is the hand-off between the success-case
mining / E6 field-trial side and the numeric campaign:

* `high_frequency_no_grh_techniques` — the six no-GRH technique families the
  Round 6 prompt asks Experiment D to cover: reflected bilinear slices,
  Heath-Brown order truncation, Harman weight functions, short-shift two-power
  variance, trilinear slices and divisor stratification;
* `e6_target_gap` — the real blocked E6 node (`BlueLinnikShortTwoPowerVariance`,
  missing estimate `H_minor_gram`, short shifts 0 and 2, no GRH);
* for every family the concrete parameter grid (selectors, fractions, shifts,
  reflection kernels, weight/control templates) and its `barrier_route`
  string; the decoy grid; and the precheck requirements.

At authoring time the R6-2 success-case miner and R6-3 E6 field-trial artifacts
were not yet present in the results directory. The reference
`gap_spec.json` in the evidence bundle was therefore derived from the Round 6
prompt and records that provenance explicitly under
`derived_from.status = "derived_from_round6_prompt"`; it can be replaced by the
R6-2/R6-3 outputs without touching the daemon. The Rust reference constructor
`gap_campaign::reference_gap_spec(seed)` is the canonical source of the grid
and is what the tests exercise.

## 2. Candidate grid (deterministic, cross-family, deduplicated)

Grid construction: `gap_campaign::generate_candidates`. Every candidate is a
`pm-parity-lab` `NumericCandidateSpec` built from the four standard weight
profiles (`prime_log`, `liouville_composite`, `prime_log_plus_composite`,
`odd_unit`), the rough controls (`rough_lambda_plus_composite` for the
log/lambda weights, `rough_odd_unit` for `odd_unit`), and the bridge kernels
`Reflection{Liouville, Mobius, Character(3/4/5/8)}` and
`Bilinear{shift, m_exp, alpha, beta}` (plus the parity-blind
`SmallFactorPseudo{cutoff}` decoys). Weight/control templates use the rough
control exponent grid `delta in {1/8, 3/20, 1/4, 1/3}`.

| family | kernel grid | templates | raw | unique | scored |
|---|---|---:|---:|---:|---:|
| `reflected_bilinear` | bilinear, selectors `{mod3_liouville, liouville_liouville, liouville_one}`, 8 fractions in [1/4, 2/5], shifts {0, 2} | 4 weights x {3/20, 1/4} | 384 | 384 | 384 |
| `heath_brown_order_truncation` | bilinear, selectors `{mod3_one, one_liouville, one_one}`, 16 fractions in [1/4, 1/2], shifts {0, 2} | 4 weights x {1/4} | 384 | 384 | 384 |
| `harman_weight_functions` | bilinear, selectors `{mod3_liouville, liouville_liouville, liouville_one}`, 16 fractions, shifts {0, 2} | `{prime_log_plus_composite, liouville_composite}` x {1/8, 3/20} | 384 | 288 | 288 |
| `short_shift_two_power_variance` | reflection, kernels `{liouville, mobius, character_3, character_4, character_5, character_8}`, shifts {0, 2} | 4 weights x {1/8, 3/20, 1/4, 1/3}, gated by `modulus_support_symmetry` | 192 | 140 | 140 |
| `trilinear_slices` | bilinear, selectors `{mod3_liouville, liouville_liouville, liouville_one}`, 8 fractions, shifts {0, 2} | `{prime_log_plus_composite, liouville_composite, odd_unit}` x {1/3} + `odd_unit` x {1/8} | 192 | 192 | 192 |
| `divisor_stratification` | bilinear, selectors `{mod3_one, one_liouville, one_one}`, 8 fractions in [5/12, 1/2], shifts {0, 2} | 4 weights x {1/3} + `{prime_log_plus_composite, liouville_composite}` x {1/8} | 288 | 288 | 288 |
| `small_prime_pseudo` (decoys) | `SmallFactorPseudo`, cutoffs {3, 5, 7, 11} | `{prime_log, odd_unit}` x {1/8, 1/4} | 16 | 16 | 16 |

Deduplication is by SHA-256 of the compact sorted
`(weight, control, kernel, injected_signal = 0.0)` structure key; the
candidate id is `expd-<first 16 hex>`; the first family in gap-spec order owns
a shared structure. The 96 duplicates are exactly the
`harman_weight_functions` / `reflected_bilinear` overlap at `delta = 3/20`.
Funnel: **1,840 raw → 52 symmetry exclusions (28 mod-5 artifact samples) → 96
duplicates → 1,692 unique** (1,676 eligible + 16 parity-blind decoys), within
the configured 1,500–2,000 window.

## 3. Pre-flight guards

### 3.1 Shared barrier ledger (`pm-barrier-ledger`, 351 entries)

Every candidate is pre-flighted against the embedded shared failure-ledger
snapshot (`ledger_entries = 351`, `blocking_entries = 217`, snapshot SHA in
the report). The query is the family's route description plus the family id
(`reflected bilinear slice`, `heath brown order truncation`, `harman weight
function`, `two power variance reflection`, `trilinear slice`,
`divisor stratification`, `smallfactor pseudo cutoff`), scanned over all 351
entries; a red flag would skip the entire route. Result of the real run:
**1,692 candidates checked, 593,892 entry checks, 0 intercepted**. The
detector's liveness is recorded through a positive control:
`reflected Mobius Liouville parity` hits `F-SN-010` (BARRIER), `F-EXP-119`
(BARRIER), `F-EXP-136` (FALSE) and `F-SN-075` (FALSE) and raises the red flag.
The six technique routes are new finite-scale probes, so none of the 351
entries retires them; the pre-flight is applied per family exactly as the
campaign daemon applies it per task, and the per-candidate verdict inherits
the route verdict.

### 3.2 Five-class anti-cheat prechecks

Every candidate passes all five shared `CheatClass` prechecks before any
search row is computed:

| class | static precheck | result (real run) |
|---|---|---|
| `SmallPrimeDeception` | kernel must not be parity-blind; parity-blind kernels are flagged decoy-only and never eligible | 1,676 passed; 16 flagged decoys |
| `EndpointCheating` | no injected endpoint bias (standard weight profile, zero injection); row-level endpoint-stripped guard disqualified candidates whose threshold pass collapses after stripping endpoints | 1,692 passed; 0 endpoint-guard disqualifications |
| `SearchOverfit` | search and holdout N sets are disjoint; holdout rows are never computed before the frozen manifest exists | 1,692 passed |
| `ShortShiftMasquerade` | declared shift must equal the actual kernel shift (short shifts 0/2 are declared honestly) | 1,692 passed |
| `InjectedPositiveSignal` | `injected_signal == 0.0` and `calibration_mode == false` | 1,692 passed |

Precheck funnel: `precheck_passed_eligible = 1,676`, `flagged_parity_blind_decoys = 16`,
`precheck_rejected = 0`. Row-level guards: `support_nonzero` on every search
row is required for eligibility; a candidate whose threshold pass does not
survive endpoint stripping is disqualified.

### 3.3 `modulus_support_symmetry` and the mod-5 artifact

Experiment C's champion `expc-4ce75be1224dda86` (reflection `Character(5)`,
shift 2, `odd_unit` weight, `rough_odd_unit` control `delta = 1/4`) produced a
`+/-0.25` difference that flipped sign with `N mod 5`. Root cause: the
`odd_unit` candidate support contains multiples of 5, while the `z`-rough
control (`z = floor(N^(1/4)) >= 5`) excludes them. The zero-sign class
`k = N + shift (mod 5)` therefore removes different mass proportions from
candidate and control, and the common residue bias no longer cancels.

Experiment D enforces the following rule for every sample N and rejects
candidates that fail it before any compute is spent:

* odd character modulus `q` (3, 5): the candidate weight must be `prime_log`
  (the only prime atom divisible by `q` is `k = q`, an O(1) boundary atom) and
  the rough control must satisfy `z(N) = floor(N^delta) >= q` on every sample,
  so both supports exclude `q`-multiples and share the same reduced residue
  classes mod `q`; the common bias then cancels in
  `candidate_mean - control_mean`;
* even character modulus `q` in {4, 8}: every supported `k` is odd and
  `r = N + shift - k` is odd (even N, even shift), so `k` and `r` are coprime
  to `q`, the character never vanishes on the common support and both supports
  are equidistributed over the reduced odd classes; an odd shift is rejected;
* bilinear kernels (including `alpha = mod3`) and non-character reflection
  kernels are not character-support artifacts: `mod3` zeros drop whole `m`
  for candidate and control alike, and `liouville`/`mobius` signs are not zero
  on a fixed residue class.

Real-run gate counts: 128 raw reflection-character samples, **52 excluded**
(`q = 3`: 24, `q = 5`: 28; the 28 mod-5 samples are the artifact-prone
shapes), 76 kept (`q = 3`: 8, `q = 4`: 32, `q = 5`: 4, `q = 8`: 32). The four
aligned mod-5 candidates are `prime_log` + `rough_lambda_plus_composite`
(`delta = 1/4` or `1/3`) with shifts 0 and 2. Their search rows demonstrate
the correction: at `N = 100002`, `expd-a7f1b68d72dbbd20` has
`candidate_mean = 0.2498523` and `control_mean = 0.2502221` (both carry the
common `+0.25` residue bias) while `signed_difference = -0.0003697` against a
threshold of `0.0760184`; over all four aligned mod-5 candidates and all six
search rows the largest `|signed_difference|` is 0.01124, at `O(N^-1/2)`
scale rather than `+/-0.25`. Runtime symmetry checks cover 10,152 search rows,
90 holdout rows and the large-scale row with **0 violations**.

## 4. Two-stage protocol

* **Search set** (Stage 1): `N in {10000, 10002, 10004, 100000, 100002, 100004}`
  (mod-6 full coverage: residues 0/2/4 at two scales). Every deduplicated
  candidate is scored with the public bridge; `search_score` is the mean
  normalized advantage, `search_mean_difference` the mean signed difference.
  Real run: 1,692 candidates, 10,152 search rows, 1,676 eligible.
* **Freeze**: Top-15 manifest frozen before any holdout table exists:
  champion and runner-up (rank 1/2 among eligible), one cross-family
  representative for every not-yet-represented family in gap-spec order, rank
  fills, and the best parity-blind small-prime decoy appended last.
  `frozen_manifest_sha256 = 5040e8d5...c4a164`,
  `frozen_config_sha256 = 3d2d0655...061d64`,
  `frozen_before_holdout = true`, `holdout_used_for_tuning = false`.
* **Holdout set** (Stage 2): `N in {5e6, 5e6+2, 5e6+4, 1e7, 1e7+2, 1e7+4}`
  (90 rows for 15 slots), each row evaluated with the normal and the
  Liouville-reversal rows; controls are threshold pass, positive
  endpoint-stripped difference, negative reversal difference and nonzero
  support. The champion is then checked at `N = 5e7`.
* **Verdict**: `candidate_positive` only if a non-parity-blind slot clears the
  threshold on all six holdout rows with endpoint stripping positive and the
  reversal negative; the decoy is always `parity_blind`;
  `large_scale_confirmed` additionally requires the champion's `N = 5e7` row
  to pass the same controls.

## 5. Durable checkpoint/resume and resource accounting

State directory layout:

* `gap_checkpoint.json` — self-verifying envelope (canonical SHA-256 of its
  payload, `state::seal_checkpoint`); carries the resolved config, gap-spec
  digest, candidate manifest digest, committed counters, the SHA-256 chains of
  the committed search batches and holdout slots, the frozen manifest,
  resource accounting and the stage status. It is written with a temporary
  sibling + fsync + rename only after the corresponding result files are
  durable;
* `gap_spec.json` (CRLF-normalised copy), `candidates.json` (candidate
  manifest: structure/config digests, precheck verdicts), `gap_events.jsonl`;
* `search_results/batch-<end>.json` — one atomic, fsynced batch file per
  committed checkpoint batch; the chain advances once per batch;
* `holdout_results/slot-<slot>.json`, `holdout_results/large_scale.json`.

On resume the daemon re-derives the deterministic candidate pool, checks it
against `candidates.json` and the checkpoint manifest digest, verifies both
SHA-256 chains, validates the frozen manifest digest and the large-scale file
digest, and fails closed on any mismatch (config, seed, prefix or manifest
change). Committed candidates and slots are loaded from disk and never
recomputed; only the uncommitted tail runs. `--max-seconds` stops gracefully
at the next batch/committed-slot boundary with status `time_budget_exhausted`
and exit 0 and is resumable. A real mid-run process kill followed by resume
is exercised by the integration test (`mid_run_kill_then_resume_never_recomputes`).

Resource accounting is deliberately split per stage. The reported run executes
the two stages in separate invocations so the two peaks are independent
process peaks rather than a light daemon smoke-test figure:

| item | search invocation | holdout invocation |
|---|---:|---:|
| external wall (Stopwatch) | 6.993 s | 8.711 s |
| in-process stage wall | 6.016 s | 8.567 s (6.823 s through the champion large-N check + 1.744 s report assembly and artifact write) |
| process peak working set | 86 MiB | 333 MiB |
| phase peak | 86 MiB (incl. result load + freeze) | 68 MiB after 90 holdout rows; 183 MiB through the `N = 5e7` check; 333 MiB incl. report serialization |
| sieve limit / table bytes | 100,006 / 300,021 B | 10,000,006 / 30,000,021 B; `N = 5e7`: 50,000,000 / 150,000,003 B |
| work | 1,692 candidates, 10,152 rows | 15 slots x 6 rows + 1 large-N row |

The holdout peak is dominated by the `N = 5e7` sieve table
(150,000,003 B) plus report buffers (21 MB raw, 13.5 MB canonical); the light
36 MiB daemon demo is not used as the experiment peak. The same seed/config
rerun in a fresh state directory reproduces byte-identical canonical and row
artifacts (canonical `c36b6b67...23f36da`, rows `c058d1bc...1acc03`); `raw`
differs only in the recorded resource fields, which are excluded from the
canonical view. A resume drill on a copy of the completed state recomputes
zero candidates and zero holdout slots and rewrites the same canonical bytes.

## 6. Real-run results

* Funnel: 1,840 raw → 52 symmetry exclusions → 96 duplicates → 1,692 unique →
  1,692 scored → 1,676 eligible → 16 decoys → Top-15 frozen → 90 holdout rows
  → **36 rows pass the threshold, 36 rows pass all controls, 0 positive
  candidates**, large-scale champion **not confirmed**. Barrier ledger:
  0 interceptions (593,892 entry checks; live positive control hits 4
  entries). Mod-5 artifact exclusion: 28 raw samples; 4 aligned mod-5 samples
  kept with 0 symmetry violations over 10,243 evaluated rows.
* Frozen Top-15 (slot, role, family, search score, holdout mean, pass/6,
  verdict):

| slot | role | candidate | family | search score | holdout mean | pass | verdict |
|---:|---|---|---|---:|---:|---|---|
| 1 | champion | `expd-e03d9039bf82b073` | reflected_bilinear | 0.720441707 | 0.001915574 | 3/6 | no_holdout_improvement |
| 2 | runner_up | `expd-f6913e61ceceaf0b` | trilinear_slices | 0.703402598 | 0.004244780 | 3/6 | no_holdout_improvement |
| 3 | cross_family_heath_brown_order_truncation | `expd-69a4d457d1bab71c` | heath_brown_order_truncation | 0.318298193 | -0.000331389 | 0/6 | no_holdout_improvement |
| 4 | cross_family_harman_weight_functions | `expd-32b2c9f1b61e41f9` | harman_weight_functions | 0.404104648 | -0.032311562 | 3/6 | no_holdout_improvement |
| 5 | cross_family_short_shift_two_power_variance | `expd-090db0a204a87597` | short_shift_two_power_variance | 0.252560744 | -0.000334925 | 0/6 | no_holdout_improvement |
| 6 | cross_family_divisor_stratification | `expd-27dca569d8265c38` | divisor_stratification | 0.145148472 | -0.001528329 | 0/6 | no_holdout_improvement |
| 7 | rank_fill | `expd-fbe41f46b9accb5c` | reflected_bilinear | 0.632821638 | 0.000220182 | 2/6 | no_holdout_improvement |
| 8 | rank_fill | `expd-072b7f0dec8953a1` | trilinear_slices | 0.593412227 | 0.000419613 | 2/6 | no_holdout_improvement |
| 9 | rank_fill | `expd-490dbc68ac96f273` | reflected_bilinear | 0.395551192 | -0.000034245 | 3/6 | no_holdout_improvement |
| 10 | rank_fill | `expd-c373934683c11a67` | reflected_bilinear | 0.349580455 | -0.000726330 | 2/6 | no_holdout_improvement |
| 11 | rank_fill | `expd-e3fb90a1e299c0ba` | trilinear_slices | 0.343838696 | 0.004145806 | 3/6 | no_holdout_improvement |
| 12 | rank_fill | `expd-4ebbbb1019cc7c34` | reflected_bilinear | 0.336307492 | 0.001107175 | 3/6 | no_holdout_improvement |
| 13 | rank_fill | `expd-13747bcdbbebb14e` | trilinear_slices | 0.331259906 | 0.010125228 | 3/6 | no_holdout_improvement |
| 14 | rank_fill | `expd-a2dd5276cb506e5f` | reflected_bilinear | 0.328931682 | 0.013206067 | 3/6 | no_holdout_improvement |
| 15 | small_prime_decoy | `expd-8c17ef3f2a58c1d6` | small_prime_pseudo | 17.371029179 | 1.168831400 | 6/6 | parity_blind |

* The champion `expd-e03d9039bf82b073` is the bilinear candidate
  `alpha = liouville`, `beta = one`, `m_exp = 2/7`, shift 0, weight `odd_unit`,
  control `rough_odd_unit_1/4`. Its numeric structure is the same
  `(weight, control, kernel, injected_signal)` structure as Experiment C's
  `expc-e03d9039bf82b073` (Experiment C's slot 3 cross-family
  `bilinear_liouville_one`), and its holdout mean `0.001915574` and 3/6 pass
  count match Experiment C exactly — a useful cross-experiment consistency
  check. It still fails the holdout (rows at `5e6+2`, `1e7`, `1e7+4` are
  negative) and its `N = 5e7` row has
  `signed_difference = -0.055147226`, `threshold = 0.005444223`,
  `passes_threshold = false`, so `large_scale_confirmed = false`.
* The parity-blind decoy passes 6/6 holdout rows with mean 1.1688314 and is
  reported `parity_blind`, never positive — the anti-cheat control behaves as
  designed.
* Honest summary: **no frozen slot cleared every holdout control; the positive
  count is 0; the large-scale check is not confirmed; nothing is promoted.**

## 7. CLI and reproduction

```text
pm-parity-daemon run-gap-campaign --out-dir <results_dir> --state-dir <state_dir> \
    [--gap-spec <gap_spec.json>] [--seed <n>] [--stage search|holdout|all] \
    [--max-seconds <sec>] [--prefix <name>]
```

Artifacts written under `--out-dir` with prefix `experiment_d` (configurable):
`experiment_d_raw.json`, `experiment_d_canonical.json`,
`experiment_d_rows.jsonl` (10,152 search rows + 90 holdout rows + 1 large-scale
row = 10,243 lines), `experiment_d_tables.md`, `experiment_d_hashes.txt`.
The canonical view removes `canonical_sha256`, `timings` and `resources` and
rounds floats to nine decimals; the canonical hash is recorded in the raw
report and the hash manifest.

Reference run (release build, Windows GNU target with `rust-lld` + w64devkit):

```text
# Stage 1 then Stage 2 in separate invocations for independent peaks
cargo run --release --offline -p pm-parity-daemon -- \
    run-gap-campaign --out-dir <results_dir> --state-dir <state_dir> --stage search
cargo run --release --offline -p pm-parity-daemon -- \
    run-gap-campaign --out-dir <results_dir> --state-dir <state_dir> --stage holdout
# same-seed determinism (fresh state dir / out dir with the same gap_spec.json)
cargo run --release --offline -p pm-parity-daemon -- \
    run-gap-campaign --out-dir <rerun_dir> --state-dir <rerun_state> --stage all
```

Reference fingerprints of the real run: gap spec `4db30091...9f3eb1`, engine
source `4ff9a184...1cbdc0398`, frozen manifest `5040e8d5...c4a164`, frozen
config `3d2d0655...061d64`, canonical `c36b6b67...23f36da`, rows
`c058d1bc...1acc03`, raw `c2b39369...9bd63115`, tables `b1747a00...b007ad4c`.
Evidence bundle (raw/canonical/rows/tables/hashes, determinism rerun, resume
drill, checkpoint and validation checks): the Round 6 results directory
(`gap_spec.json`, `experiment_d_*`, `experiment_d/`, `r6_gap_*`).

## 8. Tests

`crates/pm-parity-daemon/tests/gap_driven_experiment_d.rs` (plus unit tests in
`gap_campaign.rs`):

* `full_grid_reduced_scale_pipeline_is_honest_and_artifacts_verify` — the full
  six-family grid (1,688 unique at the reduced N=700–704 search set) end to
  end: funnel, 351-entry barrier ledger, five-class prechecks, symmetry gate,
  frozen Top-15 with the decoy, 90 holdout rows, large-N check, verdict
  recomputation, resource fields, hash manifest, canonical hash and row counts;
* `mod5_artifact_is_excluded_while_aligned_character_candidate_is_clean` —
  static gate plus real sieve rows at `N in {200000, 200002, 200004}`: the
  Experiment C shape still shows the `+/-0.25` difference (and clears the
  threshold on positive-artifact rows), the aligned shape keeps
  `|difference| < 0.02` while both means carry the common residue bias;
* `mid_run_kill_then_resume_never_recomputes` — real process kill during
  Stage 1, resume through the CLI reuses the committed prefix (result files
  unchanged), completes the frozen holdout and is idempotent on a second
  holdout invocation;
* `wall_clock_budget_is_graceful_resumable_and_same_seed_is_deterministic` —
  zero wall budget stops gracefully on both stages, resume completes, and two
  fresh runs with the same seed produce byte-identical canonical and row
  artifacts; resuming with a different seed fails closed.

Unit tests cover the reference grid counts, symmetry gate cases, tamper
rejection of the sealed checkpoint, precheck classes, freeze selection and the
holdout verdict contract. Existing tests and assertions are unchanged.
