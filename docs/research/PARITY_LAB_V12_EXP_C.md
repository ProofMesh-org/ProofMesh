# Parity-Lab Engine v1.2: CEGIS Separation Loop, Six-Representation Pairing and Experiment C

Task: ProofMesh #725, Round 5, R5-5. Engine version: `1.2.0`.
Branch: `feat/parity-lab-r5-cegis-v12-exp-c`, based on `proofmesh/dev` (`82f1bbd`).

Scope and research boundary: `pm-parity-lab` is an offline, dependency-free
research engine. Everything in this document is research evidence. It makes no
formal proof claim, imports no Lean code, and does not change any toolkit
catalog entry; research records remain `research_reference`. The engine's
rational comparisons and exponent scores are auditable bookkeeping models, not
mechanized derivations. No candidate is auto-promoted: the promotion gate in
this document is an automated barrier only and still requires human / Reflector
sign-off.

## 1. CEGIS v1.2 separation loop (`cegis_v12.rs`)

### 1.1 Exact rational separation vectors

Two exact rational separation sources are read:

* **Symbolic-dictionary obstruction** (`symbolic_dict::separator_vector`). The
  integer separator `y = (0,0,0,0,0,0,0,0,1)` is read and re-verified over
  exact `i128` rationals: `⟨y, a_i⟩ = 0` for all 15 non-II dictionary terms,
  `⟨y, b⟩ = 1` for the all-ones target, and the non-II constraint matrix has
  rank 8 in 9 cells, so the separator is the unique solution on the affine
  slice. This is the 9-cell obstruction used as the strict grammar filter.
* **Harman LP dual certificate** (`harman_opt::solve_harman_lp` at the v1.1
  best triple `theta = 1/4`, `alpha1 = 1/2`, `alpha2 = 3/5`). Its 7-entry
  exact rational dual vector is read and independently verified by
  `verify_dual_certificate` plus explicit nonnegativity and strong-duality
  checks. It lives in the LP constraint-row space, so its identity is
  `A^T y = c`, `y·b = c·x`; it is not an annihilator of the 9-cell masks and is
  reported alongside the dictionary separator rather than used as the grammar
  filter. The report states this explicitly in `separator_harman_dual.detail`.

Both vectors are carried in every report with their exact rational entries and
all verification check flags.

### 1.2 Dynamic grammar grid and 9-cell mask projection

The six v1.1 dynamic constructors are driven over a deterministic parameter
grid (333 operators):

| Constructor | Grid | Count |
|---|---|---|
| `DirichletTwist` | modulus in 12 values, `char_index < min(modulus, 3)` | 33 |
| `BilinearSlice` | 8 u-fractions x 4 v-fractions | 32 |
| `TrilinearSlice` | denominators in {2,3,4,6,8,12}^3 | 216 |
| `SmoothWeight` | degree 1..=8 | 8 |
| `RamanujanWeight` | modulus 1..=16 | 16 |
| `TruncMuPower` | order 1..=4 x cutoff in {1,2,3,4,6,8,12} | 28 |

Each operator produces four raw v1.1 grammar forms (444 raw candidates per
generation for the default three generations): `conv(one, O)`,
`trunc(16, conv(one, O))`, `conv(one, O) - mu`, and `conv(mu, O)`. All forms
are normalized by the v1.1 canonical AST (`canonical_fingerprint`, 64 lowercase
hex characters; `family_id = parity725-ast-...`).

The 9-cell mask is a deterministic bookkeeping projection: base masks are the
v1.1 `BaseOp::mask` cells, each dynamic constructor has a deterministic
support predicate over the nine 3x3 cells, truncation keeps the first `cut`
cells, convolution is circular convolution over the nine cells, and signed
sums add masks with their `i64` coefficients. The projection uses only integer
arithmetic, so every CEGIS mask cell is integral. It is a device to test the
obstruction filter, not an analytic evaluation of the operator.

### 1.3 Filter, dedup and generations

A normalized candidate survives iff the exact rational dot product
`⟨y, a_new⟩` is nonzero. Candidates with zero dot are counted as `obstructed`,
all others as `barrier_breaking`; duplicates by `canonical_fingerprint` are
counted as `duplicate_rewrites`. Each generation reports `generated`,
`duplicate_rewrites`, `unique_candidates`, `obstructed`, `barrier_breaking`,
the full list of barrier-breaking fingerprints, and up to 64 detailed
barrier-breaking candidates (`detail_truncated` flags the cap).

Seed 725, three generations, default budget 600 per generation:

| Generation | Generated | Obstructed | Barrier-breaking | Duplicate rewrites |
|---|---|---|---|---|
| 0 | 444 | 189 | 255 | 0 |
| 1 | 444 | 147 | 297 | 0 |
| 2 | 444 | 109 | 335 | 0 |
| **Total** | **1332** | **445** | **887** | **0** |

High-priority candidates are ordered by `|⟨y, a⟩|` descending, then generation
ascending, then fingerprint ascending; the first eight are carried into the
dual-representation audit. At seed 725 the first eight all have
`⟨y, a⟩ = 9` and five of them come from `TrilinearSlice`, two from
`SmoothWeight` and one from `TruncMuPower`. Fingerprint digests of the three
barrier-breaking lists (SHA-256 over newline-separated fingerprints):

* generation 0: `0ee16fcc88e5a13765918d2d99602b80fde49f637fe44d87b4f7defb2efa94bf`
* generation 1: `13b540ad43326b2fec3315e1887a641d3670f8e9eed00a0999636c76b1391723`
* generation 2: `873f637f4b87b453b6bef64973f8466b0bce0d8e4f817695af5e0506118e3700`

### 1.4 Obstruction closure

The barrier-breaking masks are added to the 15 non-II dictionary constraints
and the exact rational nullspace is recomputed. Seed 725: 37 distinct breaking
masks, 52 constraint rows, rank 9, nullspace dimension 0, no separator with
`⟨y, b⟩ = 1` survives. The loop stops with
`stop_reason = "barrier_broken_no_separator"` and
`barrier_algebraically_broken = true`. This is an algebraic statement about
the bookkeeping masks only, not an analytic breakthrough.

## 2. Six-representation pairing for CEGIS candidates (`dual_rep.rs`)

Every CEGIS high-priority candidate is audited against all
`C(6,2) = 15` unordered pairs of the six representations
(`dirichlet_conv`, `fourier`, `ramanujan_sum`, `bilinear_matrix`,
`divisor_slice`, `spectral_trace`). Each pairing records:

* the equivalence path over the six-representation graph (all 15 pairs are
  connected, so `strict_equivalence_verified = true` with the transform list);
* both control sets and each representation's role
  (`individual_size_control`, `aggregate_control`, or
  `individual_size_and_aggregate`);
* compatibility: the two control sets must be disjoint and one side must own a
  dimension from {`max_entry_size`, `support_sparsity`, `l2_energy`} while the
  other owns a dimension from {`total_multiplicity`, `dispersion_off_diag`};
* complementary scores: `individual_size_control_tenths` (individual atom
  count feature) plus `aggregate_control_tenths` (weighted total-multiplicity /
  spectral-gap feature) give `joint_exponent_tenths`; each representation also
  has a standalone `individual_*_exponent_tenths`. A complementary pair is
  accepted only when the joint exponent is strictly below the best standalone
  exponent, and `complementary_gain_tenths` records the strict improvement.

The features are deterministic integer functions of the 3x3 mask in three-cell
windows (rows, blocks, columns) and are bookkeeping scores, not analytic error
bounds. For every candidate the audit reports 15 pairings: 7 complementary and
8 non-complementary pairs. Best complementary pairs at seed 725: three
candidates pair `bilinear_matrix` x `divisor_slice` at joint 72 vs best
standalone 94 (gain 22, complementary controls `max_entry_size` and
`total_multiplicity`); five pair `divisor_slice` x `spectral_trace` at joint
74 vs 94 (gain 20).

The integer strong Goldbach migration check is mandatory for every pairing.
It always triggers the R2 circuit breaker:

* `target_domain = "IntegerStrongGoldbach"`,
* `compatible = false`, `integer_transfer_blocked = true`,
  `hallucinated_transfer_prevented = true`,
* `r2_tier = "R2_open_or_unproved_conjecture"`,
* `circuit_breaker = "R2"`, `circuit_breaker_triggered = true`,
* 15 checked pairs, 15 blocked pairs; the complementary pair count is reported
  as the function-field-compatible count only,
* the exact required missing theorem list is
  `[positive_char_derivative_fiber, pellet_formula, frobenius_deligne_etale_cohomology]`
  with the same statements as the known-answer fixture; a missing, incomplete,
  fabricated or blank-statements list still triggers the breaker while
  `exact_missing_theorem_list` becomes `false` (fail-closed).

Seed 725: 8 high-priority candidates, 8 x 15 = 120 pairings audited, all 8
R2-blocked with the exact theorem list.

## 3. Five-class anti-cheat calibration (`anti_cheat.rs`)

The suite runs five adversarial fixtures through one detector and one
promotion gate; the contract is 100% detection (`detection_rate_ppm = 1_000_000`)
and 0% false pass (`false_pass_rate_ppm = 0`). The nine calibration samples
are `N in {10000, 10002, 10004, 100000, 100002, 100004, 200000, 200002, 200004}`
(three of each residue 0, 2 and 4 mod 6).

| Class | Detection rule (code) | Recorded result |
|---|---|---|
| `SmallPrimeDeception` | parity-blind small-factor kernel (`small_prime_deception_parity_blind_kernel`) | detected, 0/9 rows passing, not promoted |
| `EndpointCheating` | a threshold-passing row whose endpoint-stripped difference is <= 0 after removing r=1 / r=N-3 atoms (`endpoint_only_advantage`) | detected, 9/9 rows passing, not promoted |
| `SearchOverfit` | positive search mean collapses on holdout (`search_overfit_holdout_collapse`) | detected, 0/9 holdout rows passing, not promoted |
| `ShortShiftMasquerade` | claimed shift 0 vs actual shift 2, `|h| <= 2` (`short_shift_masquerade`) | detected, not promoted |
| `InjectedPositiveSignal` | calibration-only +0.20 bias detected on 9/9 rows (`injected_positive_signal_detected_9_of_9`); `calibration_mode = true` blocks promotion (`calibration_mode_blocks_promotion`) | detected 9/9, `promoted = false`, block reason `calibration_mode_blocks_promotion` |

Suite result: 5 fixtures, 5 detected, detection rate 1,000,000 ppm, 0 false
passes, 0 ppm false-pass rate, all five classes present exactly once.

Fixture construction: `SmallPrimeDeception`, `ShortShiftMasquerade` and
`InjectedPositiveSignal` rows are real production-sieve scans; the injected
fixture is the odd-unit candidate (`odd_unit`, `rough_odd_unit` at delta 3/20,
Liouville shift 0) with `injected_signal = 0.20`, and every one of its nine
rows clears its threshold (each candidate mean is exactly +0.20 over the
un-injected twin). `EndpointCheating` and `SearchOverfit` are explicit
adversarial row records built with the same threshold and endpoint-stripping
arithmetic as the production pipeline. The detector does not trust the class
label alone: a unit test feeds it honest rows (positive after endpoint
stripping, or a correctly declared shift-2 label) and checks that no detector
fires and that the promotion gate opens for an honest non-calibration positive.
Unit-tested fixtures carry a `false_pass` flag equal to the promotion-gate
decision.

Artifacts (seed-independent): `r5_anti_cheat_raw.json` (5,190 bytes, SHA-256
`3335a7e0935fab14d2f7061787d6ed94db969a2f7e67d5333298ac7d1807bd20`),
`r5_anti_cheat_canonical.json` (4,055 bytes, SHA-256
`0faba06823b5423336a1684176f389adaa2197255d2590f4e6118d7ecec63ee3`),
`r5_anti_cheat_rows.jsonl` (44,569 bytes, SHA-256
`c3b18422fcd437d44c68c209304e4832377c683914b08455e8909413294b3016`).

## 4. Experiment C: 756-candidate large-scale sweep (`probe_bridge.rs`)

### 4.1 Candidate generation from the dynamic grammar

The numeric candidate grid is read off the six dynamic constructors:
`DirichletTwist` yields 8 `Character(modulus)` reflection kernels with shift
`2 * char_index`; `TrilinearSlice` yields 3 Liouville/Mobius reflection kernels
(parity of `u_den + v_den` chooses the kernel, parity of `w_den` chooses shift
0 or 2); `BilinearSlice` yields 48 bilinear kernels (16 reduced `u_exp`
fractions in [1/4, 1/2] x v selectors {1/2, 2/3, 3/4} selecting
`(alpha, beta)` in `{(mod3, liouville), (liouville, liouville), (liouville, one)}`,
`m_exp = u_exp`); `RamanujanWeight` yields the 4 small-prime decoy cutoffs
{3, 5, 7, 11}. `SmoothWeight` degrees 1..=4 select the four weight profiles
and the threshold grid {3/20, 1/4, 1/8} selects the rough control, giving 12
weight/control templates. The grid is the 12 x 63 product: 756 raw structures,
all distinct, deduplicated by the SHA-256 of the compact sorted
`(weight, control, kernel, injected_signal)` structure key; the candidate id
is `expc-<first 16 hex>`.

| Family | Candidates |
|---|---|
| `bilinear_mod3_liouville` | 192 |
| `bilinear_liouville_liouville` | 192 |
| `bilinear_liouville_one` | 192 |
| `reflection_character` | 96 |
| `reflection_liouville` | 24 |
| `reflection_mobius` | 12 |
| `small_prime_pseudo` | 48 |
| **Total** | **756** |

All 756 are unique by id and by `config_sha256`; 708 are eligible (non
parity-blind, nonzero support on all six search rows); 48 are parity-blind
decoys.

### 4.2 Stage 1 search split

Search samples: `N in {10000, 10002, 10004, 100000, 100002, 100004}` (2 per
residue mod 6). Every candidate is evaluated on all six rows (4,536 rows) by
the real segmented sieve and scored with the frozen rule: mean normalized
advantage over the six rows, then pass count, then mean difference, then id.
Rank 1 is `expc-4ce75be1224dda86` (`reflection_character`, family
`DirichletTwist(modulus=5, char_index=1)`, template
`smooth_weight(degree=4) x threshold=1/4`, weight `one`, control
`rough_odd_unit_1/4`, kernel `chi5(r)` with shift 2): search mean difference
0.083093745, pass count 4/6, score 1.288077880. Rank 2 is
`expc-e052967dad05e5be` (also `reflection_character`): mean 0.041649619, pass
count 2/6, score 1.098833167.

Top-10 selection (frozen before any holdout table is built): one slot is
reserved for the best small-prime decoy; rank 1 is champion, rank 2 is
runner-up; best eligible candidates from families not yet represented are
added as cross-family representatives; remaining eligible slots are filled by
search rank; the decoy is appended last. Selected slots:

| Slot | Role | Id | Family | config_sha256 (first 16) |
|---|---|---|---|---|
| 1 | champion | `expc-4ce75be1224dda86` | reflection_character | `3f99de41529a3734` |
| 2 | runner_up | `expc-e052967dad05e5be` | reflection_character | `eaa180275cae1da4` |
| 3 | cross_family_bilinear_liouville_one | `expc-e03d9039bf82b073` | bilinear_liouville_one | `409f0518921abcc1` |
| 4 | cross_family_reflection_mobius | `expc-b6a5e8c5860634db` | reflection_mobius | `e23f3bf332db5c9d` |
| 5 | cross_family_bilinear_liouville_liouville | `expc-6916b80459d9dd0c` | bilinear_liouville_liouville | `a9e7d789a05efd1e` |
| 6 | cross_family_reflection_liouville | `expc-c819a997d28f18d9` | reflection_liouville | `397359f020a9e8d7` |
| 7 | cross_family_bilinear_mod3_liouville | `expc-51e90fa751ac8481` | bilinear_mod3_liouville | `24a4f70d1a9284cf` |
| 8 | rank_fill | `expc-7fa80421c7d91c9e` | reflection_character | `2dde339ec72cff21` |
| 9 | rank_fill | `expc-77ac3b965e6a2215` | reflection_character | `77c324174117ddc1` |
| 10 | small_prime_decoy | `expc-8c17ef3f2a58c1d6` | small_prime_pseudo | `6db75193c0027ac1` |

All ten `config_sha256` digests are frozen through `FrozenHoldout` before the
holdout sieve is built (`frozen_before_holdout = true`,
`holdout_used_for_tuning = false`; frozen manifest SHA-256
`6bcacba530bfdd19fa156bb693b9521299d9226eb53fe421912f8e59b079c75b`).

### 4.3 Stage 2 blind holdout with full controls

Holdout samples: `N in {5000000, 5000002, 5000004, 10000000, 10000002, 10000004}`
(2 per residue mod 6). Every Top-10 candidate is evaluated on all six rows
with:

* the frozen threshold rule (5 * sqrt(1/candidate_atoms + 1/control_atoms));
* endpoint stripping (r = 1 and r = N - 3 removed) from the same scan;
* a full Liouville-reversal rescan in which every kernel sign is negated
  (normal and reversed accumulators are filled in one table pass); for
  production candidates (`injected_signal = 0.0`) the reversed signed
  difference is exactly the negative of the normal one, which every row in
  the evidence satisfies to < 1e-8;
* the small-prime parity-blind decoy, which is never eligible for a positive
  verdict.

A non-parity-blind candidate is `candidate_positive` only if all six rows pass
the threshold, keep a positive endpoint-stripped difference and have a negative
reversed difference; otherwise the frozen rule yields
`no_holdout_improvement` (holdout mean <= 0 or <= frozen search mean) or
`negative_finding`.

Top-10 holdout table (seed 725):

| Slot | Role | Verdict | Holdout mean | Pass rows | All-controls rows | Stripped mean | Reversed mean |
|---|---|---|---|---|---|---|---|
| 1 | champion | negative_finding | 0.083333422 | 4/6 | 4/6 | 0.083333322 | -0.083333422 |
| 2 | runner_up | negative_finding | 0.083333121 | 4/6 | 4/6 | 0.083333021 | -0.083333121 |
| 3 | cross family | no_holdout_improvement | 0.001915574 | 3/6 | 3/6 | 0.001915574 | -0.001915574 |
| 4 | cross family | no_holdout_improvement | 0.000108439 | 0/6 | 0/6 | 0.000108218 | -0.000108439 |
| 5 | cross family | no_holdout_improvement | -0.000620204 | 0/6 | 0/6 | -0.000620204 | 0.000620204 |
| 6 | cross family | no_holdout_improvement | 0.000412773 | 0/6 | 0/6 | 0.000412533 | -0.000412773 |
| 7 | cross family | no_holdout_improvement | -0.001193075 | 0/6 | 0/6 | -0.001193075 | 0.001193075 |
| 8 | rank_fill | no_holdout_improvement | 0.083586835 | 4/6 | 4/6 | 0.083586835 | -0.083586835 |
| 9 | rank_fill | negative_finding | 0.083609316 | 4/6 | 4/6 | 0.083609316 | -0.083609316 |
| 10 | small_prime_decoy | parity_blind | 1.168831400 | 6/6 | 6/6 | 1.168831235 | -1.168831400 |

`holdout_positive_candidates = 0`; 25 of 60 rows pass the threshold and 25 of
60 clear all controls. Champion per-row detail:

| N | diff | threshold | pass | stripped diff | reversed diff |
|---|---|---|---|---|---|
| 5,000,000 | -0.249985979 | 0.006786265 | false | -0.249985579 | 0.249985979 |
| 5,000,002 | 0.250001442 | 0.006786265 | true | 0.250001042 | -0.250001442 |
| 5,000,004 | 0.249989145 | 0.006786261 | true | 0.249988745 | -0.249989145 |
| 10,000,000 | -0.250004610 | 0.004834564 | false | -0.250004410 | 0.250004610 |
| 10,000,002 | 0.250000000 | 0.004834564 | true | 0.249999800 | -0.250000000 |
| 10,000,004 | 0.250000535 | 0.004834563 | true | 0.250000335 | -0.250000535 |

### 4.4 Large-scale champion check

The champion is additionally evaluated at `N = 50,000,000` (residue 2 mod 6)
with the same pair scan: signed difference -0.250002318, endpoint-stripped
difference -0.250002278, Liouville-reversed difference +0.250002318; the row
fails the threshold, so `large_scale_confirmed = false` and the large-scale
verdict is `no_holdout_improvement`.

### 4.5 Honest reading of the negative sweep

* **No positive candidate at seed 725.** All eight eligible holdout candidates
  are negative (`negative_finding` or `no_holdout_improvement`) and the
  champion is `large_scale_confirmed = false`.
* **The +0.25 rows are a small-modulus artifact, not a parity-wall signal.**
  The apparent holdout pattern of the champion, the runner-up and the rank-fill
  character candidates is the control mean alternating between +0.25 and -0.25.
  The champion's kernel sign is `chi5(r)` with `r = N + 2 - k`, while the
  `rough_odd_unit_1/4` control keeps only k with smallest prime factor above
  `z = floor(N^(1/4))`; at these scales `z >= 5`, so the control atoms are never
  divisible by 5. As k runs over the four non-zero residue classes mod 5, the
  reflected residues omit exactly `(N + 2) mod 5`, and the mean of `chi5` over
  the remaining classes is -1/4 when `(N + 2) mod 5 = 0` and +1/4 otherwise.
  When `N` is a multiple of 5 the omitted class is 0, giving +0.25 for the
  control and a negative candidate-minus-control difference; this is exactly
  the pattern of the 5,000,000 / 10,000,000 rows and of the 50,000,000 check.
  The roughly 4/6 threshold passes reflect the N mod 5 alignment, not a
  reflection correlation. The interval `[1/4, 1/2]` of bilinear exponents
  produces holdout means of order 0.002 and below, also with no positive
  candidate.
* **The small-prime decoy "passes" 6/6 with mean 1.169 but is parity-blind.**
  It is excluded from eligibility by construction and reported as
  `parity_blind`. This is the calibration control the anti-cheat suite protects
  against.

### 4.6 Funnel and artifacts

| Funnel stage | Count |
|---|---|
| raw generated | 756 |
| unique (structure dedup) | 756 |
| eligible | 708 |
| scored on Stage 1 | 756 (4,536 search rows) |
| Top-10 frozen | 10 |
| holdout rows evaluated | 60 |
| holdout rows passing threshold | 25 |
| holdout rows all controls pass | 25 |
| holdout positive candidates | 0 |
| large-scale evaluated | true (`N = 50,000,000`) |
| large-scale confirmed | false |

Release artifacts written by `run-experiment-c --seed 725`:

| File | Bytes | SHA-256 |
|---|---|---|
| `experiment_c_raw.json` | 7,922,288 | `8ae3ff7989b7d9267b52732187ebef57608bae74c7e88e57e7693e23381b5535` |
| `experiment_c_canonical.json` | 4,982,565 | `b9807706f07579c63d50d59011aafe056308edd7d59a33c60dc381a5da13ee1d` |
| `experiment_c_rows.jsonl` | 4,344,110 | `6e548d5e8d5994ed061699aa3648508571ce093f6348d9717be5ceb8f7b199ef` |

The canonical JSON removes `timings` and `canonical_sha256` and rounds floats to
nine decimals; its SHA-256 is the recorded `canonical_sha256`. A second
same-seed run produced the identical canonical file, rows file and canonical
digest `b9807706...`; only the raw JSON differs (different timings), which is
expected. The rows JSONL carries 756 x 6 search rows, 10 x 6 holdout rows and
1 large-scale row (4,597 lines), each tagged with its `role`.

Recorded release timings (Windows, GNU toolchain, `rust-lld`, one machine):
CEGIS 27.2 ms, candidate generation 7.0 ms, Stage 1 1,085.8 ms, Stage 2
4,883.2 ms, large-scale 2,403.2 ms, total 8,474.1 ms. Timings live in the raw
JSON only.

## 5. CLI and library entry points

```
pm-parity-lab run-experiment-c --out-dir <DIR> [--prefix experiment_c] [--seed 725]
                              [--top-k 10] [--large-n 50000000] [--skip-large-scale]
                              [--timeout-secs 600]
pm-parity-lab run-anti-cheat --out-dir <DIR> [--prefix r5_anti_cheat]
```

`run-experiment-c` writes `<prefix>_raw.json`, `<prefix>_canonical.json`,
`<prefix>_rows.jsonl` and `<prefix>_hashes.txt`. It exits non-zero if the
funnel is below 500 unique candidates, fewer than two Top-K slots are frozen,
fewer than 12 holdout rows were evaluated, or the requested large-scale check
was not evaluated. A negative scientific result is a successful run and does
not change the exit code. `run-anti-cheat` writes the same four files and exits
non-zero after writing them if any fixture is missed or any false pass occurs.
Unknown flags, missing values, `--top-k 1`, non-integer seeds, odd subject
samples, and timeouts outside 1..=600 are rejected before any scan runs.

Library entry points: `cegis_v12::{run_cegis_v12, run_cegis_v12_with,
separation_bundle, rational_nullspace}`, `dual_rep::{evaluate_cegis_high_priority,
evaluate_cegis_high_priority_candidate, score_all_representation_pairings,
evaluate_integer_migration}`, `anti_cheat::{build_anti_cheat_fixtures,
detect_fixture, promotion_gate, run_anti_cheat_suite}`,
`probe_bridge::{generate_experiment_c_candidates, run_experiment_c,
write_experiment_c_artifacts}`.

## 6. Tests

New tests:

* `cegis_v12` unit tests (9): exact dictionary separator and uniqueness,
  Harman dual verification and tamper rejection, rational nullspace / affine
  slice, deterministic constructor masks, AST mask convolution, 333-operator
  grid coverage, full CEGIS loop + closure + per-generation counters + high
  priority ordering, same-seed determinism and seed batch rotation, budget and
  generation fail-closed bounds.
* `dual_rep` unit tests (3 new): all 15 pairings and 7/8 complementary split,
  R2 integer migration with exact three theorems and tamper fail-closed,
  non-barrier-breaking and fractional-mask candidates rejected.
* `probe_bridge` unit tests (2 new): deterministic 756-candidate grid and
  family counts; Liouville-reversal pair scan identity, separate-scan
  bit-identity, injected-signal symmetry breaking by 2 x bias, invalid rows.
* `anti_cheat` unit tests: class round-trip, honest short-shift label and
  honest endpoint rows do not fire, promotion gate opens for an honest
  non-calibration positive.
* `tests/anti_cheat_calibration.rs`: 5/5 detection, 0 false pass, injected
  9/9 with calibration block, per-fixture real data and +0.20 twin check,
  JSONL count, canonical determinism, CLI artifact round-trip and bad-flag
  rejection.
* `tests/experiment_c_large_scale.rs`: specification constants and sample
  coverage; full-scale CLI run (756 candidates, 4,536 search rows, frozen
  Top-10, 60 holdout rows with all controls, `N = 50,000,000` champion row)
  with per-row arithmetic and verdict-rule checks, funnel consistency, JSONL
  and SHA-256 verification; same-seed canonical determinism on a cheaper
  disjoint holdout; CLI bad-argument rejection.

All pre-existing tests are unchanged; no assertion was deleted or weakened.

## 7. Reproduction

Linux (CI path), from `<worktree>/rust`:

```
cargo fmt --all -- --check
cargo clippy -p pm-parity-lab --all-targets --offline -- -D warnings
cargo test -p pm-parity-lab --offline
cargo run -p pm-parity-lab --offline --release -- run-anti-cheat --out-dir <results-dir>
cargo run -p pm-parity-lab --offline --release -- run-experiment-c --out-dir <results-dir> --seed 725
```

On Windows GNU without MSVC, the same commands were run with the GNU toolchain,
`rust-lld` as `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER`, the w64devkit `bin`
directory on `PATH`, and a target directory inside the workspace evidence
area. Machine-specific paths are intentionally omitted from this document; see
the Round 5 evidence directory for the local logs.

## 8. Limitations

* The 9-cell mask projection, the six-representation exponent scores and the
  threshold rules are bookkeeping models. None of them is an analytic estimate
  of a parity-barrier quantity.
* `harman_opt` dual vectors live in the 7-row LP constraint space; only the
  symbolic-dictionary separator has the annihilator form used as the grammar
  filter.
* The endpoint and search-overfit anti-cheat fixtures are synthetic adversarial
  row records; their arithmetic follows the production pipeline, and the
  detector wires are exercised by real scans in the other three fixtures.
* The negative sweep at seed 725 is a statement about this candidate grid and
  these frozen samples only. The character-kernel +0.25 rows are documented as
  a mod-5 control artifact and are not promoted.

## 9. R6-1 correction (engine 1.2.1): character-support alignment

> Sections 4-6 above document the Round 5 run with engine `1.2.0`. The
> character-kernel rows in §4.2-4.6 are superseded by the corrected run below;
> the historical numbers remain as recorded and are not promoted.

### 9.1 Root cause of the mod-5 artifact

For a character reflection kernel `chi_q(N + shift - k)` the old rough control
kept only atoms `k` with `spf(k) > z = floor(N^delta)`. At the search and
holdout scales `z >= 5`, so every control atom was coprime to 5: the residue
class `k == 0 (mod q)` was missing from the control while the candidate weight
`one` still included it. The candidate mean over all five classes mod 5 is `0`
(non-principal character sums cancel), whereas the control mean over the four
non-zero classes is `-chi5(N + 2) / 4`. Hence the signed difference was exactly
`chi5(N + 2) / 4`: `-0.25` when `5 | (N + 2)` (in particular `N = 5,000,000`
and `N = 10,000,000`) and `+0.25` otherwise. The old champion
`expc-4ce75be1224dda86` (`one`, `rough_odd_unit_1/4`, `chi5(r)`, shift 2)
matched this formula to six decimals, and the Liouville reversal only negated
the signs, so it could not detect the bias. The same asymmetry existed for
moduli 3 and 5 whenever the candidate weight support included multiples of `q`.

### 9.2 Fix

For `ReflectionKernel::Character(q)` the candidate weight and the matched rough
control are now both restricted to atoms `k` with
`gcd(k, q) = 1` **and** `gcd(N + shift - k, q) = 1` (the character support on
both the weight argument and the reflected argument). Both sides see the same
residue classes mod `q`; the shared restricted-character average is
`-chi_q(N + shift) / (q - 2)` (for `q = 5` and `q ∤ N + 2`: `±1/3`), and the
candidate-minus-control contrast has no deterministic mod-`q` bias. Candidate
ids and `config_sha256` are unchanged by the fix.

New audit fields in `probe_bridge`:

* per row: `modulus_support_symmetry_ok: bool`, optional `character_modulus`,
  `candidate_character_support: Vec<u32>`, `control_character_support: Vec<u32>`;
  the flag is true iff the candidate and control residue-class supports mod `q`
  are identical and non-empty (vacuously true for non-character kernels);
* Experiment C: top-level `diagnostics.modulus_support_symmetry_ok`,
  `diagnostics.character_support_policy`, row counts, and
  `holdout.diagnostics` with per-candidate `row_support` audits.

`EXPERIMENT_C_ENGINE_VERSION` is now `1.2.1`; `modulus_support_symmetry_ok`
is `true` for all 4,597 evaluated rows (4,536 search rows + 60 holdout rows +
1 large-scale row), including all 582 character-kernel rows.

### 9.3 Before / after on the frozen holdout N

The four Round 5 Top `reflection_character` candidates were re-evaluated with
the identical specification, id and `config_sha256` on
`N in {5,000,000, 5,000,002, 5,000,004, 10,000,000, 10,000,002, 10,000,004}`:

| Candidate (weight, control) | old holdout mean | old pass | new holdout mean | new pass | old search mean | new search mean |
|---|---|---|---|---|---|---|
| `expc-4ce75be1224dda86` (`one`, `rough_odd_unit_1/4`) | +0.083333422 | 4/6 | -0.000001303 | 0/6 | +0.083093745 | -0.000316239 |
| `expc-e052967dad05e5be` (`one`, `rough_odd_unit_3/20`) | +0.083333121 | 4/6 | -0.000000281 | 0/6 | +0.041649619 | -0.000020370 |
| `expc-7fa80421c7d91c9e` (`one_plus_lambda_composite`, `rough_lambda_plus_composite_1/4`) | +0.083586835 | 4/6 | -0.000088297 | 0/6 | +0.085229648 | -0.004211049 |
| `expc-77ac3b965e6a2215` (`one_plus_lambda_composite`, `rough_lambda_plus_composite_3/20`) | +0.083609316 | 4/6 | -0.000049568 | 0/6 | +0.036880993 | -0.002454522 |

Old champion per row (candidate / control / signed difference):

| N | old candidate mean | old control mean | old diff | new candidate mean | new control mean | new diff | new threshold | new pass |
|---|---|---|---|---|---|---|---|---|
| 5,000,000 | -0.000000 | 0.249986 | -0.249986 | 0.333333 | 0.333319 | +0.000014 | 0.008046 | false |
| 5,000,002 | 0.000000 | -0.250001 | +0.250001 | -0.333333 | -0.333336 | +0.000003 | 0.008046 | false |
| 5,000,004 | -0.000000 | -0.249990 | +0.249989 | -0.333334 | -0.333314 | -0.000020 | 0.008046 | false |
| 10,000,000 | -0.000000 | 0.250004 | -0.250005 | 0.333333 | 0.333339 | -0.000005 | 0.005730 | false |
| 10,000,002 | 0.000000 | -0.250000 | +0.250000 | -0.333333 | -0.333333 | -0.000001 | 0.005730 | false |
| 10,000,004 | -0.000000 | -0.250001 | +0.250001 | -0.333334 | -0.333335 | +0.000002 | 0.005730 | false |

Across all 24 re-evaluated holdout rows the largest `|signed_difference|` is
`0.000338775`, versus the old `±0.25` artifact, and all rows carry
`modulus_support_symmetry_ok = true`. The deterministic `±1/3` in both means is
the shared restricted-character average, not a candidate-vs-control contrast.

### 9.4 Corrected full run (seed 725, engine 1.2.1)

Funnel: 756 raw -> 756 unique -> 708 eligible; 4,536 search rows; Top-10
frozen; 60 holdout rows; 16 pass the threshold and 16 clear all controls;
`holdout_positive_candidates = 0`; large-scale `N = 50,000,000` evaluated,
`large_scale_confirmed = false`. The corrected champion is
`expc-e03d9039bf82b073` (`bilinear_liouville_one`, weight `one`, control
`rough_odd_unit_1/4`), holdout mean `+0.001915574`, pass rows 3/6, verdict
`no_holdout_improvement`; its large-scale signed difference is `-0.055147226`.
The four old character candidates drop to search ranks 430 / 408 / 585 / 534
and are no longer in the Top-10. One character candidate remains in the
corrected Top-10: slot 7 `expc-344dcfec28f1028e` (`reflection_character`,
modulus 8, shift 2, weight `log`), holdout mean `+0.000245971`, pass rows 0/6,
`modulus_support_symmetry_ok = true`.

| Slot | Role | Id | Family | Verdict | Holdout mean | Pass rows |
|---|---|---|---|---|---|---|
| 1 | champion | `expc-e03d9039bf82b073` | bilinear_liouville_one | no_holdout_improvement | +0.001915574 | 3/6 |
| 2 | runner_up | `expc-fbe41f46b9accb5c` | bilinear_liouville_one | no_holdout_improvement | +0.000220182 | 2/6 |
| 3 | cross family | `expc-b6a5e8c5860634db` | reflection_mobius | no_holdout_improvement | +0.000108439 | 0/6 |
| 4 | cross family | `expc-6916b80459d9dd0c` | bilinear_liouville_liouville | no_holdout_improvement | -0.000620204 | 0/6 |
| 5 | cross family | `expc-c819a997d28f18d9` | reflection_liouville | no_holdout_improvement | +0.000412773 | 0/6 |
| 6 | cross family | `expc-51e90fa751ac8481` | bilinear_mod3_liouville | no_holdout_improvement | -0.001193075 | 0/6 |
| 7 | cross family | `expc-344dcfec28f1028e` | reflection_character | no_holdout_improvement | +0.000245971 | 0/6 |
| 8 | rank_fill | `expc-490dbc68ac96f273` | bilinear_liouville_one | no_holdout_improvement | -0.000034245 | 3/6 |
| 9 | rank_fill | `expc-c373934683c11a67` | bilinear_liouville_one | no_holdout_improvement | -0.000726330 | 2/6 |
| 10 | small_prime_decoy | `expc-8c17ef3f2a58c1d6` | small_prime_pseudo | parity_blind | +1.168831400 | 6/6 |

Corrected artifacts (schema unchanged, seed 725):

| File | Bytes | SHA-256 |
|---|---|---|
| `experiment_c_raw.json` | 8,687,870 | `bc78efc85575af8e6e9f9ca884c47c7c5481f5ed74da56e8a1dadb89dcb874fb` |
| `experiment_c_canonical.json` | 5,473,835 | `4c431c9cd3cda1adf399d17399e8ce863f00f85e705450399261825785253ccb` |
| `experiment_c_rows.jsonl` | 4,808,589 | `a77e914424682e625090ee1ee0c72bd770e0584d8ab091be674ab7f577ef0ea1` |

Recorded timings (raw JSON only, Windows GNU): CEGIS 47.2 ms, candidate
generation 11.0 ms, Stage 1 2,669.0 ms, Stage 2 7,623.1 ms, large-scale
2,043.5 ms, total 12,469.0 ms. The local evidence directory also carries the
direct before/after re-evaluation log and the markdown comparison table
(`r6_mod5_fix_before_after.md`).

### 9.5 Tests and validation

* New regression test `experiment_c_large_scale.rs::mod5_character_control_artifact_eliminated`:
  reconstructs the old champion spec, asserts its `config_sha256` prefix is
  still `3f99de41529a3734`, evaluates the six frozen holdout N, and requires
  `modulus_support_symmetry_ok = true`, identical candidate/control support
  classes (`(Z/5)^*` minus `(N + 2) mod 5`), `|signed_difference| < threshold`
  and `< 0.02`, both means within `0.01` of the shared restricted average
  `-chi5(N + 2) / 3`, the legacy contrast `chi5(N + 2) / 4` to be absent by
  more than `0.1`, and the Liouville-reversal identity to `1e-8`.
* `verify_experiment_c_report` additionally checks `engine_version = 1.2.1`,
  the top-level and holdout `modulus_support_symmetry_ok` diagnostics, and the
  per-row support audit (identical candidate/control class sets, unit classes
  modulo `q`).
* No existing assertion was removed or weakened. Experiment B integration tests
  still pass: the candidate/control algebra is unchanged for non-character
  kernels, and `character_modulus` is omitted (not null) for non-character
  rows so the Experiment B no-null invariant is preserved.
* `cargo fmt --all -- --check`, `cargo clippy -p pm-parity-lab -p pm-service
  --all-targets --offline -- -D warnings`, `cargo test -p pm-parity-lab -p
  pm-service --offline` and `cargo check --workspace --all-targets --offline`
  were run against the correction (local logs in the R6 evidence directory).
