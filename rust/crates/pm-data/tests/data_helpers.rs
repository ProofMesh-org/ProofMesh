use pm_data::{DataError, PgPoolConfig, SystemRepository};
use pm_domain::*;

fn runtime() -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.into(),
        version: HOST_VERSION.into(),
        api_mode: "headless".into(),
        database_backend: "postgresql".into(),
        backend: "lean".into(),
        verifier_mode: "remote".into(),
        public_dashboard: true,
        auth_required: true,
        github_login: true,
        endpoints: Default::default(),
    }
}

#[test]
fn error_mapping() {
    use DataError::*;
    let msg = || "detail".to_string();
    for (err, expected) in [
        (NotFound(msg()), DomainError::NotFound(msg())),
        (Conflict(msg()), DomainError::Conflict(msg())),
        (PoolTimeout(msg()), DomainError::ServiceUnavailable(msg())),
        (Unavailable(msg()), DomainError::ServiceUnavailable(msg())),
        (Query(msg()), DomainError::Internal(msg())),
        (Decode(msg()), DomainError::Internal(msg())),
    ] {
        assert_eq!(err.into_domain(), expected)
    }
}

#[test]
fn schema_names() {
    for name in ["pm_test_1", "_private", "CaseSensitive"] {
        assert!(PgPoolConfig::default().with_schema(name).validate().is_ok())
    }
    for name in [
        "",
        "a b",
        "a\"b",
        "x; DROP TABLE tasks",
        "0schema",
        "a.b",
        &"s".repeat(64),
    ] {
        assert!(PgPoolConfig::default()
            .with_schema(name)
            .validate()
            .is_err())
    }
}

#[tokio::test]
async fn pg_system_metadata_is_available_before_the_first_connection() {
    let pool = pm_data::PgPoolHandle::connect_lazy(&PgPoolConfig::default()).unwrap();
    let repo = pm_data::PgSystemRepository::new(pool, runtime());
    assert!(repo.is_wired());
    assert_eq!(repo.runtime_info().unwrap(), runtime());
}
