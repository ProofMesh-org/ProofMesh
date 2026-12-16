# Parity-Lab segmented sieve benchmark (`pm-parity-lab`, #725 Slice 1)

This document records the memory/runtime envelope and deterministic checks for
the dependency-free Rust engine `rust/crates/pm-parity-lab`. All measurements
below were taken in the repository's GitHub Actions `ProofMesh Rust CI`
`linux` workspace-test job (debug test profile, GitHub-hosted runner, run
`49323834745`, job `151774104038`, 2026-12-14). The same tests run on every
PR and fail if the boundary values or prime counts drift.

## CLI benchmark

```sh
cargo run --manifest-path rust/Cargo.toml -p pm-parity-lab -- bench \
  --n 10000000 --max-n 10000000 --timeout-secs 120
```

`bench` validates `n <= max-n <= 100000000` and `timeout-secs in 1..=600`
before allocating the tables, then prints elapsed milliseconds, prime count,
table bytes, lambda/SPF byte split, and a SHA-256 fingerprint of both tables.

## Measured results (debug build in CI)

| Limit `N` | Elapsed | Table bytes | MiB | Prime count | Notes |
| ---: | ---: | ---: | ---: | ---: | --- |
| `10^7` | 1817.3 ms | 30,000,003 | 28.61 | 664,579 | `benchmark_10m_tables_records_elapsed_and_memory` |
| `10^8` | 17,236.1 ms | 300,000,003 | 286.10 | — | `segmented_tables_1e8_boundaries_are_correct_and_deterministic` |

The `10^8` fingerprint recorded by CI was
`76fc5423789fdc1b47e7689f478f6cad3aec57367792915ac9a03172ed3cbcf9`.
The table layout is exactly three bytes per integer plus the index-0 entry:
`lambda: Vec<i8>` (one byte, `(-1)^Ω(n)`) and `spf_cap: Vec<u16>` (two bytes,
zero for primes, smallest prime factor for every composite `n <= 10^8`, which
is always `<= 10^4`). The segmented sieve uses fixed `262144`-element blocks
plus a small `sqrt(N) <= 10^4` base-prime table; no linear-sieve heap or
per-integer Python object is used.

## Deterministic checks

`tests/sieve_large.rs` asserts on `N = 10^8`:

* `lambda(100000000) = lambda(99999999) = lambda(99999998) = +1`;
* `spf(100000000) = 2`, `spf(99999999) = 3`, `spf(99999997) = 1297`;
* primes `99999989`, `99999971`, `99999959`, `99999931` are classified prime
  and `99999929` is composite with `spf = 23`;
* the table fingerprint is stable across repeated calls;
* the `10^7` prime count is exactly `664579` and `9999991` is prime.

`src/sieve.rs` additionally verifies block-boundary invariance: building with
block sizes `7`, `1009`, and the default `262144` through `N = 20000` yields
identical lambda/SPF slices and fingerprints. `src/probes.rs` pins the three
#712 fixture reports (`reflection_mobius`, `bilinear_type2`,
`short_interval_entropy`) and checks `candidate_sha256`, per-row means/masses,
rough-control `z` values, trend slopes, and `negative_finding` verdicts within
`1e-12` relative / `1e-9` absolute tolerance.

## Safety envelope

* Hard allocation ceiling `MAX_SUPPORTED_N = 100_000_000`; `--max-n` must be in
  `100..=100000000` and every candidate `even_n` / shift combination is checked
  against it before any table allocation.
* `Deadline` is polled at block boundaries, every `4096` sieve marking updates,
  and every `4096`/`16384` probe-loop iterations (including the entropy inner
  loop, where the old Python `k % 16384` guard could never fire on odd `k`).
* Timeout `0` in unit tests is rejected at the first cooperative check before
  large allocations.
* The crate has zero third-party dependencies (standard library only) and no
  Python/runtime/network coupling; the former Python probe script and its test
  module were retired under #505, reducing `docs/505-python-residual.tsv` by
  two entries.

## Reproduce locally

```sh
cargo test --manifest-path rust/Cargo.toml -p pm-parity-lab -- --nocapture
cargo run  --manifest-path rust/Cargo.toml -p pm-parity-lab -- bench --n 10000000
```

Debug-profile numbers are reported above to stay directly comparable with CI
`cargo test`; release builds are faster but must still satisfy the same
deterministic checks.
