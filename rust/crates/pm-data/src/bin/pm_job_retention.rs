//! Explicit, single-schema maintenance with database-role authorization.
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use serde_json::json;
use std::{env, error::Error, time::Duration};

const USAGE: &str =
    "Usage: pm_job_retention report SCHEMA SECONDS | compact SCHEMA SECONDS LIMIT --apply";

fn parse(args: &[String]) -> Result<(&str, i64, Option<i64>), &'static str> {
    let (schema, seconds, limit) = match args {
        [action, schema, seconds] if action == "report" => (schema, seconds, None),
        [action, schema, seconds, limit, confirm]
            if action == "compact" && confirm == "--apply" =>
        {
            (schema, seconds, Some(limit.parse().map_err(|_| USAGE)?))
        }
        _ => return Err(USAGE),
    };
    Ok((schema, seconds.parse().map_err(|_| USAGE)?, limit))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let (schema, seconds, limit) = parse(&args)?;
    let config = PgPoolConfig {
        max_connections: 1,
        statement_timeout: Some(Duration::from_secs(60)),
        ..PgPoolConfig::new(env::var("PROOFMESH_DATABASE_URL")?).with_schema(schema)
    };
    let repo = PgRepositories::new(PgPoolHandle::connect_isolated(&config).await?);
    let mut output = json!({"schema": schema, "older_than_secs": seconds});
    if let Some(limit) = limit {
        output["compacted"] = json!(
            repo.compact_settled_external_job_payloads(seconds, limit)
                .await?
        );
    } else {
        output["groups"] = json!(repo.external_job_retention_stats(seconds).await?);
    }
    println!("{output}");
    Ok(())
}

#[test]
fn external_verifier_cli_requires_explicit_apply() {
    let args = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
    assert_eq!(
        parse(&args("report public 60")).unwrap(),
        ("public", 60, None)
    );
    assert!(parse(&args("compact public 60 1")).is_err());
    assert!(parse(&args("report public 60 1 --apply")).is_err());
    assert_eq!(
        parse(&args("compact public 60 1 --apply")).unwrap(),
        ("public", 60, Some(1))
    );
}
