//! Private operator tool. The output is a candidate for independent review,
//! never a proof of ownership. No credential or connection URL in arguments.
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use std::env;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    let args: Vec<_> = env::args().skip(1).collect();
    let (legacy, uid, ticket, target) = match args.as_slice() {
        [legacy, uid, ticket] => (legacy, uid, ticket, None),
        [legacy, uid, ticket, flag, member] if flag == "--legacy-token-target" => {
            (legacy, uid, ticket, Some(member))
        }
        _ => return Err("usage: preview_contribution_rollup LEGACY_MEMBER GITHUB_ID REVIEW_REF [--legacy-token-target TARGET_MEMBER]"),
    };
    let uid = uid.parse().map_err(|_| "invalid GitHub ID")?;
    let dsn = env::var("PROOFMESH_DATABASE_URL").map_err(|_| "missing PROOFMESH_DATABASE_URL")?;
    if env::var_os("PROOFMESH_DB_SCHEMA").is_some() {
        return Err("use PROOFMESH_RUST_PG_SCHEMA instead of the legacy schema variable");
    }
    let mut config = PgPoolConfig::new(dsn);
    if env::var_os("PROOFMESH_RUST_PG_SCHEMA").is_some() {
        config =
            config.with_schema(env::var("PROOFMESH_RUST_PG_SCHEMA").map_err(|_| "invalid schema")?);
    }
    config.max_connections = 1;
    config.statement_timeout = Some(std::time::Duration::from_secs(15));
    let pool = PgPoolHandle::connect_isolated(&config)
        .await
        .map_err(|_| "cannot open review database")?;
    let repo = PgRepositories::new(pool.clone());
    let preview = match target {
        Some(member) => {
            repo.preview_legacy_token_rollup(legacy, uid, member, ticket)
                .await
        }
        None => repo.preview_contribution_rollup(legacy, uid, ticket).await,
    };
    pool.close().await;
    let value =
        preview.map_err(|_| "no eligible history or query failed; do not enable a rollup")?;
    println!("{value}");
    Ok(())
}
