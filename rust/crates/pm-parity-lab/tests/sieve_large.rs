//! Large-limit segmented sieve regression and benchmark evidence for #725 Slice 1.

use pm_parity_lab::sieve::{Deadline, Tables, MAX_SUPPORTED_N};
use std::time::Instant;

#[test]
fn segmented_tables_1e8_boundaries_are_correct_and_deterministic() {
    let started = Instant::now();
    let tables = Tables::build(MAX_SUPPORTED_N, &Deadline::from_secs(300))
        .expect("segmented tables through 1e8");
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(tables.limit(), 100_000_000);
    assert_eq!(tables.table_bytes(), 300_000_003);
    assert_eq!(tables.lambda_at(100_000_000), 1);
    assert_eq!(tables.lambda_at(99_999_999), 1);
    assert_eq!(tables.lambda_at(99_999_998), 1);
    assert_eq!(tables.smallest_prime_factor(100_000_000), 2);
    assert_eq!(tables.smallest_prime_factor(99_999_999), 3);
    assert_eq!(tables.smallest_prime_factor(99_999_997), 1297);
    assert!(!tables.is_prime(100_000_000));
    assert!(tables.is_prime(99_999_989));
    assert_eq!(tables.smallest_prime_factor(99_999_989), 99_999_989);
    assert!(tables.is_prime(99_999_971));
    assert!(tables.is_prime(99_999_959));
    assert!(tables.is_prime(99_999_931));
    assert!(!tables.is_prime(99_999_929));
    assert_eq!(tables.smallest_prime_factor(99_999_929), 23);
    let fingerprint = tables.fingerprint();
    assert_eq!(fingerprint.len(), 64);
    // A second call on the same immutable tables must reproduce the same digest.
    assert_eq!(tables.fingerprint(), fingerprint);

    println!(
        "benchmark_1e8_tables elapsed_ms={elapsed_ms:.1} table_bytes={} fingerprint={fingerprint}",
        tables.table_bytes()
    );
}

#[test]
fn benchmark_10m_tables_records_elapsed_and_memory() {
    let started = Instant::now();
    let tables =
        Tables::build(10_000_000, &Deadline::from_secs(120)).expect("segmented tables through 1e7");
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(tables.prime_count(), 664_579);
    assert_eq!(tables.lambda_at(9_999_999), 1);
    assert!(tables.is_prime(9_999_991));
    assert_eq!(tables.table_bytes(), 30_000_003);
    println!(
        "benchmark_10m_tables elapsed_ms={elapsed_ms:.1} table_bytes={} prime_count={}",
        tables.table_bytes(),
        tables.prime_count()
    );
}
