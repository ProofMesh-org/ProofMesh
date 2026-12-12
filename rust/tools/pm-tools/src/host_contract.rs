//! Read-only checks for the six phase-one Host endpoints.
use reqwest::{blocking::Client, header, redirect, Url};
use serde_json::Value;
use std::time::Duration;

fn require(ok: bool, message: impl Into<String>) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(message.into())
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Str,
    Bool,
    Int,
    Dict,
    List,
}
use Kind::*;

fn fields(value: &Value, label: &str, specs: &[(&str, Kind)]) -> Result<(), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| format!("{label} must return an object"))?;
    for &(field, kind) in specs {
        let val = obj.get(field).unwrap_or(&Value::Null);
        let (valid, name) = match kind {
            Str => (val.is_string(), "str"),
            Bool => (val.is_boolean(), "bool"),
            Int => (
                val.as_number()
                    .is_some_and(|n| !n.to_string().contains(['e', 'E', '.'])),
                "int",
            ),
            Dict => (val.is_object(), "dict"),
            List => (val.is_array(), "list"),
        };
        require(valid, format!("{label} field {field} must be {name}"))?;
    }
    Ok(())
}

fn tasks(value: &Value, label: &str, expected: Option<&str>) -> Result<(), String> {
    let tasks = value
        .as_array()
        .ok_or_else(|| format!("{label} must contain a list of tasks"))?;
    for (index, item) in tasks.iter().enumerate() {
        fields(
            item,
            &format!("{label}[{index}]"),
            &[
                ("task_id", Str),
                ("module_name", Str),
                ("status", Str),
                ("open_nodes", Int),
            ],
        )?;
    }
    if let Some(id) = expected {
        require(
            tasks.iter().any(|t| t["task_id"] == id),
            format!("{label} omitted the expected task"),
        )?;
    }
    Ok(())
}

struct Host {
    client: Client,
    base: Url,
}
impl Host {
    fn get(
        &self,
        path: &str,
        status: u16,
        token: Option<&str>,
        etag: Option<&str>,
    ) -> Result<(Value, Option<String>), String> {
        let url = format!("{}{path}", self.base.as_str().trim_end_matches('/'));
        let mut request = self
            .client
            .get(url)
            .header(header::ACCEPT, "application/json");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(etag) = etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let unavailable = || format!("GET {path} failed before receiving the expected response");
        let response = request.send().map_err(|_| unavailable())?;
        let actual = response.status().as_u16();
        require(
            actual == status,
            format!("GET {path} expected HTTP {status}, got {actual}"),
        )?;
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if status == 304 {
            return Ok((Value::Null, etag));
        }
        let media = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        require(
            media.eq_ignore_ascii_case("application/json"),
            format!("GET {path} expected application/json"),
        )?;
        let bytes = response.bytes().map_err(|_| unavailable())?;
        let value = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
            .map_err(|_| format!("GET {path} returned invalid JSON"))?;
        Ok((value, etag))
    }
    fn error(&self, path: &str, status: u16, token: Option<&str>) -> Result<(), String> {
        let (error, _) = self.get(path, status, token, None)?;
        fields(
            &error,
            &format!("{} HTTP {status}", path.split('?').next().unwrap_or(path)),
            &[("error", Str)],
        )
    }
}

/// Validate all six endpoints with distinct member and verifier fixture credentials.
pub fn check_host_contract(base: &str, member: &str, verifier: &str) -> Result<(), String> {
    check_host_contract_with_task(base, member, verifier, None)
}

pub fn check_host_contract_with_task(
    base: &str,
    member: &str,
    verifier: &str,
    task: Option<&str>,
) -> Result<(), String> {
    const INVALID: &str = "Host base URL must be HTTP(S), without user info, query, or fragment";
    let (scheme, rest) = base.split_once("://").ok_or(INVALID)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    require(
        matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
            && !authority.is_empty()
            && !authority.contains('@')
            && !base.contains('\\'),
        INVALID,
    )?;
    let base = Url::parse(base).map_err(|_| "invalid Host base URL".to_string())?;
    require(
        base.host_str().is_some() && base.query().is_none() && base.fragment().is_none(),
        INVALID,
    )?;
    require(
        !member.is_empty() && !verifier.is_empty() && member != verifier,
        "use distinct member and verifier tokens",
    )?;
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| "could not initialize HTTP client".to_string())?;
    let host = Host { base, client };
    let (runtime, _) = host.get("/api/runtime", 200, None, None)?;
    fields(
        &runtime,
        "/api/runtime",
        &[
            ("service", Str),
            ("version", Str),
            ("backend", Str),
            ("api_mode", Str),
            ("database_backend", Str),
            ("public_dashboard", Bool),
            ("auth_required", Bool),
        ],
    )?;
    require(
        runtime["service"] == "ProofMesh",
        "/api/runtime expected the ProofMesh service",
    )?;
    require(
        runtime["api_mode"] == "headless" && runtime["database_backend"] == "postgresql",
        "/api/runtime expected headless PostgreSQL Host",
    )?;
    require(
        runtime["public_dashboard"] == true && runtime["auth_required"] == true,
        "/api/runtime expected a public dashboard and a protected API",
    )?;
    host.error("/api/health", 401, None)?;
    let (health, _) = host.get("/api/health", 200, Some(member), None)?;
    fields(
        &health,
        "/api/health",
        &[
            ("ok", Bool),
            ("version", Str),
            ("backend", Str),
            ("api_mode", Str),
            ("database_backend", Str),
            ("verifier_mode", Str),
        ],
    )?;
    require(health["ok"] == true, "/api/health expected ok to be true")?;
    require(
        health["api_mode"] == "headless" && health["database_backend"] == "postgresql",
        "/api/health expected headless PostgreSQL Host",
    )?;
    let live = "/api/cluster/live?public=1";
    let (snapshot, etag) = host.get(live, 200, None, None)?;
    fields(
        &snapshot,
        live,
        &[
            ("runtime", Dict),
            ("online", Dict),
            ("outcomes", Dict),
            ("tasks_summary", List),
            ("model_tiers_summary", Dict),
            ("recent_activity", Dict),
        ],
    )?;
    fields(
        &snapshot["online"],
        &format!("{live} online"),
        &[("total_nodes", Int)],
    )?;
    fields(
        &snapshot["outcomes"],
        &format!("{live} outcomes"),
        &[("tasks_total", Int)],
    )?;
    fields(
        &snapshot["recent_activity"],
        &format!("{live} recent_activity"),
        &[("recent_notes", List)],
    )?;
    require(
        snapshot["recent_activity"]["recent_notes"]
            .as_array()
            .unwrap()
            .is_empty(),
        format!("{live} returned private notes"),
    )?;
    tasks(
        &snapshot["tasks_summary"],
        &format!("{live} tasks_summary"),
        task,
    )?;
    let public = snapshot.to_string();
    require(
        !public.contains(member) && !public.contains(verifier),
        format!("{live} exposed a configured test credential"),
    )?;
    let etag = etag
        .filter(|v| {
            let tag = v.strip_prefix("W/").unwrap_or(v);
            tag.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .is_some_and(|s| !s.contains(['"', '\r', '\n']))
        })
        .ok_or_else(|| format!("{live} expected an ETag"))?;
    let (_, returned) = host.get(live, 304, None, Some(&etag))?;
    require(
        returned.as_deref() == Some(&etag),
        format!("{live} returned a different ETag with HTTP 304"),
    )?;
    let (tiers, _) = host.get("/api/models/tiers", 200, None, None)?;
    fields(
        &tiers,
        "/api/models/tiers",
        &[
            ("sources", List),
            ("tiers", Dict),
            ("difficulty_target_rank", Dict),
        ],
    )?;
    let tiers = tiers["tiers"].as_object().unwrap();
    require(
        !tiers.is_empty(),
        "/api/models/tiers expected at least one tier",
    )?;
    for tier in tiers.values() {
        fields(
            tier,
            "/api/models/tiers tier",
            &[("rank", Int), ("label", Str), ("models", List)],
        )?;
    }
    let (notices, _) = host.get("/api/site-notices", 200, None, None)?;
    fields(
        &notices,
        "/api/site-notices",
        &[("notices", List), ("next_cursor", Int)],
    )?;
    host.error("/api/site-notices?unread=invalid", 400, None)?;
    host.error("/api/tasks", 401, None)?;
    host.error("/api/tasks", 403, Some(verifier))?;
    let (items, _) = host.get("/api/tasks", 200, Some(member), None)?;
    tasks(&items, "/api/tasks", task)?;
    host.error("/api/tasks?ready_only=invalid", 400, Some(member))
}
