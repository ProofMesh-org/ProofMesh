//! Browser GitHub OAuth (`GitHubWebService`) tests against real PostgreSQL 16
//! (`PgRepositories`), keeping the outbound `GitHubWebApi` HTTP test doubles.

use async_trait::async_trait;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::DomainError;
use pm_service::account::base64url_no_pad;
use pm_service::account::web::{
    GitHubApiError, GitHubProfile, GitHubWebApi, GitHubWebService, WebFlow,
};
use pm_service::auth::{AuthService, Credentials, StaticTokenConfig};
use reqwest::Url;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

struct Cleanup {
    admin: PgPoolHandle,
    pool: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

async fn fixture() -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let dsn = test_dsn()?;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_account_web_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let cleanup = Cleanup {
        admin,
        pool: pool.clone(),
        schema,
    };
    Some((pool, repo, cleanup))
}

async fn seed_member(
    pool: &PgPoolHandle,
    github_id: i64,
    login: &str,
    member_id: &str,
    roles: &[&str],
    joined_at: f64,
) {
    let encoded = serde_json::to_string(roles).unwrap();
    sqlx::query(
        "INSERT INTO github_members \
         (github_id, login, member_id, roles, joined_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(github_id)
    .bind(login)
    .bind(member_id)
    .bind(encoded)
    .bind(joined_at)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn fetch_member(pool: &PgPoolHandle, github_id: i64) -> Option<(String, Vec<String>)> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT member_id, roles FROM github_members WHERE github_id = $1")
            .bind(github_id)
            .fetch_optional(pool.pool())
            .await
            .unwrap();
    row.map(|(member_id, raw)| (member_id, serde_json::from_str(&raw).unwrap()))
}

async fn member_count(pool: &PgPoolHandle) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM github_members")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

struct MockGitHubWebApi;

#[async_trait]
impl GitHubWebApi for MockGitHubWebApi {
    async fn identify(
        &self,
        _: &str,
        _: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GitHubProfile, GitHubApiError> {
        if code == "fail" {
            return Err(GitHubApiError::Unavailable);
        }
        assert_eq!(code, base64url_no_pad(&Sha256::digest(verifier.as_bytes())));
        Ok(GitHubProfile {
            id: 42,
            login: "octo".into(),
        })
    }
}

struct FixedProfile {
    id: i64,
    login: String,
}

#[async_trait]
impl GitHubWebApi for FixedProfile {
    async fn identify(
        &self,
        _: &str,
        _: &str,
        code: &str,
        verifier: &str,
    ) -> Result<GitHubProfile, GitHubApiError> {
        assert_eq!(code, base64url_no_pad(&Sha256::digest(verifier.as_bytes())));
        Ok(GitHubProfile {
            id: self.id,
            login: self.login.clone(),
        })
    }
}

fn flow_for(
    repo: PgRepositories,
    id: i64,
    login: &str,
    reserved: Vec<String>,
) -> GitHubWebService<PgRepositories> {
    GitHubWebService::new(
        repo,
        Arc::new(FixedProfile {
            id,
            login: login.into(),
        }),
        "app",
        "fixture",
        "https://host.test",
    )
    .unwrap()
    .with_open_registration(true)
    .with_reserved_members(reserved)
}

async fn complete_login(flow: &GitHubWebService<PgRepositories>, now: f64) -> String {
    let (nonce, url) = flow.start("/", now).await.unwrap();
    let challenge = Url::parse(&url)
        .unwrap()
        .query_pairs()
        .find_map(|(k, v)| (k == "code_challenge").then(|| v.into_owned()))
        .unwrap();
    let (token, path) = flow
        .finish(&nonce, &nonce, &challenge, now + 1.)
        .await
        .unwrap();
    assert_eq!(path, "/");
    token
}

fn web_auth(repo: PgRepositories) -> AuthService<PgRepositories> {
    AuthService::new(
        repo,
        StaticTokenConfig {
            github_login: true,
            ..Default::default()
        },
    )
}

// Keep the original libtest names by including the cases in this module.
include!("oauth.rs");
include!("first_login.rs");
