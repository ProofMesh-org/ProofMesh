use super::{build_host_router, lookup, spawn, HostConfig};
use pm_data::PgPoolConfig;
use reqwest::Client;
use serde_json::Value;

pub(super) struct Host {
    base: String,
    client: Client,
    secret: String,
}

impl Host {
    pub(super) async fn start(db: PgPoolConfig) -> Self {
        let secret = pm_service::planner::generate_entity_id("tree").unwrap();
        let members = format!("Plan:Plan-{secret}:planner;Ada:Ada-{secret}:prover;Worker:Worker-{secret}:draft_verifier;Bob:Bob-{secret}:prover;Root:Root-{secret}:admin");
        let config = HostConfig::from_lookup(lookup(&[
            ("PROOFMESH_DATABASE_URL", &db.dsn),
            ("PROOFMESH_RUST_PG_SCHEMA", db.schema.as_deref().unwrap()),
            ("PROOFMESH_CAPABILITIES", "core"),
            ("PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS", "60"),
            ("PROOFMESH_RUST_MEMBER_TOKENS", &members),
        ]))
        .unwrap();
        let base = spawn(build_host_router(&config).await.unwrap()).await;
        Self {
            base: format!("{base}/api"),
            client: Client::builder().no_proxy().build().unwrap(),
            secret,
        }
    }

    pub(super) async fn read(&self, path: &str) -> Value {
        self.get("Ada", path, 200).await
    }

    pub(super) async fn get(&self, actor: &str, path: &str, expected: u16) -> Value {
        let req = self.request(actor, path);
        let response = req.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(status, expected, "{actor} GET {path}: {text:.256}");
        serde_json::from_str(&text).unwrap()
    }

    pub(super) fn request(&self, actor: &str, path: &str) -> reqwest::RequestBuilder {
        let mut req = self.client.get(format!("{}{path}", self.base));
        if !actor.is_empty() {
            req = req.bearer_auth(format!("{actor}-{}", self.secret));
        }
        req
    }
}
