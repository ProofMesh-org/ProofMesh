use pm_data::bench::compute_percentiles;
use pm_data::{
    queue_channel_for_schema, validate_bench_schema_name, DbLoadWorkload, QUEUE_NOTIFY_CHANNEL,
};

#[test]
fn bench_schema_validation_enforces_namespace_and_identifier_rules() {
    for valid in ["pm_bench_1", "pm_bench_ci_run", "pm_bench_A0_z"] {
        assert!(validate_bench_schema_name(valid).is_ok(), "valid: {valid}");
    }
    let too_long = format!("pm_bench_{}", "a".repeat(55));
    for invalid in [
        "",
        "public",
        "proofmesh",
        "mybench_1",
        "pm_bench_",
        "pm_bench_a b",
        "pm_bench_a;DROP",
        "pm_bench_a.b",
        "pm_bench_a\"b",
        &too_long,
    ] {
        assert!(
            validate_bench_schema_name(invalid).is_err(),
            "must reject: {invalid}"
        );
    }
}

#[test]
fn percentiles_and_channel_helpers() {
    assert_eq!(compute_percentiles(&mut []), (0.0, 0.0, 0.0, 0.0));
    let mut samples = vec![50.0, 10.0, 30.0, 20.0, 40.0];
    let (p50, p95, p99, max) = compute_percentiles(&mut samples);
    assert_eq!((p50, p95, p99, max), (30.0, 50.0, 50.0, 50.0));
    assert_eq!(queue_channel_for_schema(None), QUEUE_NOTIFY_CHANNEL);
    assert_eq!(queue_channel_for_schema(Some("pm_test_1")), "pmq_pm_test_1");
    let long = "s".repeat(61);
    assert_eq!(queue_channel_for_schema(Some(&long)), QUEUE_NOTIFY_CHANNEL);
    assert_eq!(
        DbLoadWorkload::parse("cluster").unwrap(),
        DbLoadWorkload::ClusterLive
    );
    assert!(DbLoadWorkload::parse("unknown").is_err());
}
