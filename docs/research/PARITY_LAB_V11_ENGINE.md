# Parity-Lab Engine v1.1: Dynamic Operator Grammar, 30-Rule Inequality Chain Search and Benchmarks

Task: ProofMesh #725, Round 4, R4-5. Engine version: `1.1.0`.
Branch: `feat/parity-lab-r4-engine-v11`, based on `proofmesh/dev` (`fe31dfc`).

Scope and research boundary: `pm-parity-lab` is an offline, dependency-free
research engine.  Everything in this document is research evidence.  It makes
no formal proof claim, imports no Lean code, and does not change any toolkit
catalog entry; research records remain `research_reference`, and direct import
of research references stays forbidden.  The engine's rational loss values are
an auditable bookkeeping model of the named analytic estimates, not a
mechanized derivation in a proof assistant.

## 1. Dynamic operator grammar (`operator_grammar.rs`)

### 1.1 Preserved static baseline

All pre-v1.1 static bases, the 23-term symbolic dictionary, the separator
driven CEGIS expansion, the `parity725-op-<sha16>` family ids, the Lean
placeholder scaffold and the exported JSON fields are unchanged.  The
existing operator-grammar tests pass without edits.  Dynamic constructors are
strictly additive.

### 1.2 Six parameterized dynamic constructors

| Constructor | Canonical form | Validation |
|---|---|---|
| `DirichletTwist { modulus, char_index }` | `dirichlet_twist(modulus=..,char_index=..)` | `modulus >= 1`, `char_index < modulus` |
| `BilinearSlice { u_exp_num, u_exp_den, v_exp_num, v_exp_den }` | `bilinear_slice(u=num/den,v=num/den)` | denominators non-zero, exponents in `[0, 1]` |
| `TrilinearSlice { u_den, v_den, w_den }` | `trilinear_slice(u=1/..,v=1/..,w=1/..)` | denominators non-zero |
| `SmoothWeight { degree: u8 }` | `smooth_weight(degree=..)` | `degree >= 1` |
| `RamanujanWeight { modulus: u32 }` | `ramanujan_weight(modulus=..)` | `modulus >= 1` |
| `TruncMuPower { order: u8, cutoff_den: u8 }` | `trunc_mu_power(order=..,cutoff_den=..)` | `order >= 1`, `cutoff_den >= 1` |

`TruncMuPower { order: k, cutoff_den: d }` evaluates to the `k`-fold Dirichlet
convolution power of the truncated Möbius function `M_U`, where
`U = floor(bound / d)`; `order = 1, 2, 3, ...` is the Heath-Brown order.

### 1.3 Canonical AST normalization and deduplication

`DynExpr` is the raw builder AST (`Base`, `Dynamic`, `Sum`, `Conv`, `Trunc`).
`DynExpr::normalize` returns a `CanonicalAst`, a sorted signed sum of
non-sum monomials.  Normalization applies:

1. **Commutativity and associativity**: `Conv` nodes are flattened and their
   factors sorted; repeated adjacent factors are rendered once with a power
   suffix in the canonical string.
2. **Distribution**: convolution distributes over signed sums; truncation
   distributes over signed sums.
3. **Truncation idempotence**: `Trunc(a, Trunc(b, x))` becomes
   `Trunc(min(a, b), x)`.
4. **Sign normalization**: subtraction is signed addition; double negation
   cancels; like monomials are merged with exact `i64` coefficients; zero
   coefficients and zero terms are dropped.

`CanonicalAst::canonical_string` gives the unique textual form.
`canonical_fingerprint` is the SHA-256 of that string (64 lowercase hex
characters); `family_id` is `parity725-ast-<first 16 hex>`.  The dynamic
grammar keeps exactly one representative per algebraic family.

`expand_dynamic_grammar(seed, budget)` samples 4 instances per constructor
kind (24 instances) with a seeded SplitMix64, emits 9 raw syntax variants
per instance (commutation, associativity, truncation idempotence, double
negation and signed-sum reordering) and deduplicates by fingerprint.
`budget == 0` is reported as `budget_zero`; running out of budget is reported
as `budget_exhausted` and is never mistaken for grammar exhaustion.  With a
large budget the report says `grammar_exhausted` together with
`exhausted = true` and `budget_exhausted = false`.

For seed 725 the expansion generates 216 raw variants, 88 distinct
families, 128 duplicate occurrences, dedup rate `16/27` (592,592 ppm), and a
canonical representative digest
`1384030fca6e397f30a35515f1b9d56517e318ffbd980240fd45a0e50335948f`.

### 1.4 Identity rediscovery: Vaughan `K=1` and Heath-Brown `K=3`

The integer-ring evaluator computes Möbius, Liouville, divisor functions,
principal Dirichlet characters, Ramanujan sums, Dirichlet convolution and
`TruncMuPower` vectors over `i128`; non-integer operators (`Lambda`, `Log`,
smooth weights, slice operators) are rejected explicitly rather than
approximated.  Identity checks run in the integer coefficient ring.

For a chosen `bound = N` and `cutoff_den = d` (so `U = floor(N / d)`), the
grammar space contains:

* `1` represented by `trunc(1, mu)` (the convolution identity),
* `L_j = M_U^j * zeta^j` generated from `TruncMuPower { order: j }` and
  `One`,
* the tail term built from `mu - M_U` convolved with `zeta`.

Vaughan mode searches the basis `{1, M_U*zeta, (mu - M_U)*zeta}` for signed
coefficients in `[-1, 1]^3`.  Heath-Brown `K = 3` mode searches the basis
`{1, M_U*zeta, (M_U*zeta)^2, (M_U*zeta)^3, ((mu - M_U)*zeta)^3}` for signed
coefficients in `[-3, 3]^5`.  The search is an exact meet-in-the-middle
enumeration of coefficient vectors: the left half table is keyed by its
integer vector sum, the right half looks up the negated sum.  Every candidate
relation is then re-verified coefficient by coefficient by an independent
residual computation.  The expected relation is accepted only if it appears
in the searched relation set, the residual L1 norm and maximum absolute
value are both zero, the independently evaluated left- and right-hand sides
are equal, and a cross-check at `N + 64` remains zero.

Recorded seed-725 settings: `bound = 256`, `cutoff_den = 64`, `U = 4`.
`U = 4` is deliberate: the identity is non-trivial on `1..256` because the
remainder `((mu - M_U)*zeta)^3` has support above `U^3 = 64`; larger `U`
(for example `U >= 6`) makes both sides vanish identically below `(U+1)^3`,
which would be a vacuous `0 = 0` check.  The `K = 3` basis has rank 4 and
one-dimensional null space at these parameters, so exactly two signed
zero-relations exist in the search box.

| Mode | Basis size | Coeff. bound | Search space | MITM vector entries | Found relation | Zero relations | Residual L1 | Verified |
|---|---|---|---|---|---|---|---|---|
| Vaughan `K=1` | 3 | 1 | 27 | 12 | `[1, -1, -1]` | 2 | 0 | true |
| Heath-Brown `K=3` | 5 | 3 | 16,807 | 392 | `[1, -3, 3, -1, -1]` | 2 | 0 | true |

The cross-check at `N = 320` (with the same `cutoff_den`) also has zero
residual and equal hand sides.  The direct left/right evaluation is the
identity `(1 - M_U*zeta)^K = ((mu - M_U)*zeta)^K`; for `K = 1` this is the
`eps - M_U*zeta = (mu - M_U)*zeta` Vaughan seed identity, and for `K = 3`
it is the Heath-Brown power identity.

`benchmark_candidate_enumeration(seed, count, minimum)` repeatedly derives a
seeded dynamic operator, builds an AST, normalizes it and inserts the
SHA-256 fingerprint into a set.  Candidate count and unique fingerprint count
are deterministic; elapsed time and candidates/sec are measured with
`std::time::Instant` and are written only to the raw JSON.

## 2. Analytic inequality rule library (`ineq_tracker.rs`)

The library grows from 9 to **30** rules: 9 pre-existing rules are preserved
verbatim and **21 new rules** are added.  `AnalyticRule::LIBRARY_SIZE = 30`
and `AnalyticRule::NEW_RULES = 21`.  Each rule carries exact `i128` rational
`delta_theta` and `delta_log` increments, a constant factor, an optional
`max_input_theta` guard, a missing-lemma tier, a replacement suggestion and a
structural `RuleBlockKind` (`None`, `Placeholder`, `ParityObstruction`).

| # | Rule | Block | Δθ | Δlog | max input θ | Tier |
|---|---|---|---|---|---|---|
| 1 | `CauchySchwarz` | — | `+1/2` | `+1/2` | — | R2 |
| 2 | `Holder(3,2)` | — | `+1/3` | `+1/2` | — | R2 |
| 3 | `PartialSummation` | — | `0` | `+1` | — | R0 |
| 4 | `VaughanSplit(2,3)` | — | `0` | `0` | — | R0 |
| 5 | `LargeSieve` | — | `+1/4` | `0` | — | R1 |
| 6 | `BombieriVinogradov` | — | `-1/4` | `0` | `1/2` | R2 |
| 7 | `BfiSmoothModuli(theta)` | — | `-1/8` | `0` | `2/3` | R1 |
| 8 | `SiegelWalfisz` | — | `-1/4` | `+2` | `1/2` | R0 |
| 9 | `HarmanBuchstab` | — | `-1/4` | `+1` | `1` | R1 |
| 10 | `SchurTestL2` | — | `+1/8` | `+1/2` | — | R0 |
| 11 | `FiniteL2Duality` | — | `+1/16` | `+1/2` | — | R0 |
| 12 | `HalaszMontgomery` | — | `-1/8` | `+2` | `2/3` | R0 |
| 13 | `BilinearDispersion` | — | `+1/8` | `+1` | — | R0 |
| 14 | `TrilinearDispersion` | — | `+1/4` | `+3/2` | — | R1 |
| 15 | `VaughanTypeI` | — | `+1/16` | `+1/2` | — | R1 |
| 16 | `VaughanTypeII` | — | `+1/8` | `+1` | — | R1 |
| 17 | `HeathBrownK2` | — | `-1/8` | `+1` | `1` | R0 |
| 18 | `HeathBrownK3` | — | `-1/4` | `+2` | `1` | R0 |
| 19 | `PolyaVinogradov` | — | `-1/8` | `+3` | `1/2` | R0 |
| 20 | `BurgessPlaceholder` | placeholder | `0` | `0` | `1/2` | R1 |
| 21 | `WeylDifferencing` | — | `+1/4` | `+2` | — | R0 |
| 22 | `AbelSummation` | — | `0` | `+1` | — | R0 |
| 23 | `MobiusExpansion` | — | `+1/8` | `+1` | — | R0 |
| 24 | `SmoothTail` | — | `+1/16` | `+1/2` | — | R0 |
| 25 | `SiegelWalfiszMajorArc` | — | `-1/4` | `+2` | `1/2` | R0 |
| 26 | `MinorArcMean` | — | `+1/16` | `+1/2` | — | R0 |
| 27 | `BombieriVinogradovBeyondHalf` | placeholder | `-1/4` | `0` | `1/2` | R2 |
| 28 | `KloostermanWeil` | — | `-1/8` | `+2` | `2/3` | R0 |
| 29 | `ParityObstruction` | parity obstruction | `0` | `0` | — | R2 |
| 30 | `DirichletCharacterTwist` | — | `+1/16` | `+1/2` | — | R0 |

`Holder(p, q)` uses `Δθ = 1/p`, `Δlog = 1/q`.  Placeholder rules and the
parity-obstruction rule are never applied: they emit blocked suggestions with
rejection codes `placeholder_missing_lemma` and `parity_obstruction`.
`max_input_theta` violations emit `theta_above_max_input`.  The `BlockedRuleSuggestion`
JSON gains the machine-readable `rejection_code` field.

### 2.1 Bounded chain search and automatic bottleneck replacement

`search_best_inequality_chain(target, available_rules, max_depth, node_budget)`:

1. Runs the bounded breadth-first derivation search
   (`search_analytic_derivations_with_budget`) with exact rational state keys;
   states are expanded shortest-depth first and deduplicated by exact
   rational exponent.
2. Reads the largest-loss step (`bottleneck_step`, maximum `theta_loss`
   then `log_loss`, first on ties) from the best derivation.
3. For every library rule not already in `available_rules`, checks the
   structural block kind and the `max_input_theta` guard at the bottleneck
   state, then runs an augmented search over `available_rules ∪ {rule}` with
   the same `max_depth` and `node_budget`.
4. Reports for each trial: `applicable_at_bottleneck`, `rejection_code`,
   `after_final_exponent`, exact `delta_theta` / `delta_log`
   (`after - initial`, negative θ is a gain), the augmented best chain and
   whether the augmented search exhausted its node budget.
5. Selects the best strictly improving trial by (θ, log) and reports
   `gain_theta = initial.θ - improved.θ`, `gain_log_power`, and
   `verified_improvement = true` only when a strictly better verified chain
   exists.

Rejection codes are: `theta_above_max_input`, `placeholder_missing_lemma`,
`parity_obstruction`, `no_exponent_gain`, `replacement_budget_exhausted`.
Initial-search stop reasons are `no_available_rules`, `all_rules_blocked`,
`node_budget_exhausted`, `no_derivation_found`, `frontier_exhausted` and
`max_depth_reached`.

Fail-closed contract: `fail_closed` is `true` unless a strictly improving
chain was verified.  An empty rule list, a rule set where every rule is
blocked, and node-budget exhaustion all leave `verified_improvement = false`
and report distinct stop reasons.  Budget exhaustion is never reported as
`no_derivation_found`, `all_rules_blocked`, or `no_improving_replacement`;
when an augmented trial runs out of budget without finding a gain its
rejection code is `replacement_budget_exhausted`, and the report's stop
reason becomes `replacement_budget_exhausted` rather than
`no_improving_replacement`.

## 3. The four v1.1 benchmarks (`benchmarks_v11.rs`)

`pm-parity-lab run-v11-benchmarks --seed 725 --out-dir <dir>` runs all four
benchmarks plus the throughput enumeration and writes the result files
listed in Section 4.  Seed 725, engine `1.1.0`:

| Benchmark | Pass condition | Recorded result |
|---|---|---|
| 1. Vaughan identity rediscovery | zero residual, expected coefficients, cross-check, dedup representatives unique and dedup rate > 0 | relation `[1, -1, -1]`, residual L1 = 0, 2 zero-relations, dedup `16/27` (216 raw → 88 families), `grammar_exhausted` |
| 2. Heath-Brown `K=3` rediscovery | dynamic `TruncMuPower` grammar, exact integer residual zero, expected coefficients, rank-4 basis | relation `[1, -3, 3, -1, -1]` over 5 terms, residual L1 = 0, max abs = 0, `U = 4`, 2 zero-relations, search space 16,807 |
| 3. Harman parameter optimization | every valid grid LP has a verified rational dual certificate, a tampered certificate is rejected | 168 triples, 150 valid LP solutions, 150 certificates verified, 18 invalid parameter triples, tamper rejected; best `theta = 1/4`, `alpha1 = 1/2`, `alpha2 = 3/5`, upper bound `1/2`, certificate digest `5be65e140e79479daf0d8eb2c1b37e4acb8fbf382480d6af3957a3bb77016310` |
| 4. Lichtman complementarity + chain gain | function-field target compatible; integer strong Goldbach blocked with exactly 3 missing theorems and `fail_closed`; 30-rule chain improves | function field passes; integer target reports `[positive_char_derivative_fiber, pellet_formula, frobenius_deligne_etale_cohomology]`, `compatible = false`, `R2_open_or_unproved_conjecture`; chain starts at `(17/16, 1/2)` via `VaughanTypeI`, 20 replacement trials, best replacement `HarmanBuchstab` reaches `(1/2, 2)`, `delta_theta = -9/16`, `delta_log = +3/2`, `gain_theta = 9/16`; trials: 6 improved, 4 `no_exponent_gain`, 7 `theta_above_max_input`, 2 `placeholder_missing_lemma`, 1 `parity_obstruction` |

Benchmark 4's initial rule set is a ten-rule lossy classical subset
(`CauchySchwarz`, `LargeSieve`, `BilinearDispersion`, `VaughanTypeI`,
`VaughanTypeII`, `WeylDifferencing`, `MobiusExpansion`, `SmoothTail`,
`MinorArcMean`, `DirichletCharacterTwist`); the replacement domain is all 30
rules.  The bottleneck is `VaughanTypeI` (`+1/16` θ) and the best replacement
is `HarmanBuchstab` with the augmented chain `[HarmanBuchstab, HarmanBuchstab]`.

### 3.1 Throughput enumeration

Recorded seed-725 run: `candidates_enumerated = 100,000`,
`unique_fingerprints = 8,613`, `elapsed_ms = 2903.3188`,
`candidates_per_sec = 34,443.34` (debug build on the recording machine).
These timing numbers live in the raw JSON only; the canonical JSON keeps
`candidates_enumerated`, `unique_fingerprints`, `minimum_required`,
`meets_minimum` and `enumeration_mode`.

### 3.2 Deterministic canonical JSON

The canonical JSON is the deterministic core: schema, engine version, seed,
the four benchmark objects (identities, dedup representatives, certificates,
evaluation records and replaceable-rule trials), summary and the canonical
throughput fields.  It contains no timings and no filesystem paths.  The
canonical SHA-256 is computed over the exact bytes of
`r4_v11_benchmarks_canonical.json` (pretty-printed with sorted keys plus a
trailing newline).  The raw JSON repeats the core and adds `timings`,
throughput `elapsed_ms` / `candidates_per_sec` and `canonical_sha256`.
`r4_v11_benchmarks_hashes.txt` records both file names, byte lengths and
SHA-256 digests plus benchmark pass counts and rule counts.

Recorded seed-725 files:

* `r4_v11_benchmarks_canonical.json`: 76,900 bytes, SHA-256
  `0ff77cc0443edc06c8540748937d4fc94f8e1c2923b4784fca77898c1a3ba825`.
* `r4_v11_benchmarks_raw.json`: 77,233 bytes, SHA-256
  `f99391f5bb34a8379a2cfc27b508524e6f23ef1ff178cb58c2d4edd79e718424`.

Re-running with the same seed must reproduce the canonical JSON bytes and
hash exactly; the raw hash may change because it contains real timings.
The integration test `tests/engine_v11_benchmarks.rs` asserts byte identity
of the canonical JSON for two same-seed runs and collects the files written
by the CLI from two separate output directories.

## 4. CLI and artifacts

```
pm-parity-lab run-v11-benchmarks --seed <u64> --out-dir <DIR>
```

Writes into `<DIR>`:

* `r4_v11_benchmarks_raw.json`
* `r4_v11_benchmarks_canonical.json`
* `r4_v11_benchmarks_hashes.txt`

and prints a JSON summary containing `benchmarks_passed`,
`benchmarks_total`, `all_passed`, `canonical_sha256`, `raw_sha256` and the
three file names.  A failing benchmark makes the command exit non-zero after
writing the artifacts (fail-closed).  Missing or malformed `--seed`, missing
`--out-dir` and unknown flags are rejected.

The library entry points are `run_v11_benchmarks(seed)` (returns both JSON
cores and both hashes) and `write_v11_benchmark_artifacts(out_dir, seed)`.

## 5. Tests

`cargo test -p pm-parity-lab --offline` covers:

* all pre-existing operator-grammar, inequality-tracker, harman, dual-rep,
  loop, CLI, experiment and sieve tests (the only modified pre-existing
  assertion is the rule-library count, strengthened from `9` to `30` with
  the 21 new labels added);
* new operator-grammar unit tests: dynamic constructor validation, canonical
  AST normalization (commutativity, associativity, truncation idempotence,
  sign merging, double negation), family dedup and budget semantics,
  Vaughan and Heath-Brown rediscovery, degenerate-parameter rejection and
  deterministic enumeration;
* new inequality-tracker unit tests: bottleneck replacement with exact
  rational gains, rejection codes, and fail-closed behavior for empty,
  all-blocked and budget-exhausted searches;
* `tests/engine_v11_benchmarks.rs`: all four benchmarks pass, canonical
  determinism, raw timing presence, 30-rule/21-new counts, throughput
  threshold `>= 100,000` candidates, CLI artifact round-trip and bad-flag
  rejection.

## 6. Reproduction

On Linux (CI path), from `<worktree>/rust`:

```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p pm-parity-lab --offline
cargo run -p pm-parity-lab --offline -- run-v11-benchmarks --seed 725 --out-dir <results-dir>
```

On Windows GNU without MSVC, the same commands were run with the GNU
toolchain, `rust-lld` as the linker, the w64devkit `bin` directory on `PATH`
and a target directory inside the workspace evidence area.  Machine-specific
paths are intentionally omitted from this document; see the Round 4 evidence
directory for the local logs.
