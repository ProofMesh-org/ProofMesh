//! Aggregated `GET /api/admin/overview` assembly in the `pm-host` composition root (#1003).
//!
//! Keeps deployment configuration strictly sanitized: no database DSN, host/member
//! credentials, or GitHub OAuth secrets are ever stored in [`AdminOverviewSummary`]
//! or serialized into the overview payload.

use super::live_cache::{swr_window_for, TtlCache};
use super::read::emit_live_cache_checkpoint;
use super::*;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Mutex;

const MAX_ADMIN_LIVE_SLOTS: usize = 8;

/// Cache key for the `live` block inside `GET /api/admin/overview`.
/// Admin views are caller-independent once `require_admin_role` succeeds.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AdminLiveKey {
    pub(crate) tier_digest: String,
    pub(crate) online_window_bits: u64,
    pub(crate) host_started_bits: Option<u64>,
}

/// Short-TTL + bounded SWR + singleflight cache for `AdminOverview.live`.
/// When `ttl == Duration::ZERO`, falls back to zero-staleness in-flight
/// singleflight coalescing so concurrent admin polls never run parallel loads.
pub(crate) struct AdminLiveCache {
    pub(crate) ttl: Duration,
    swr_window: Duration,
    slots: Mutex<HashMap<AdminLiveKey, Arc<TtlCache<Value>>>>,
    zero_ttl_flights: InFlightCoalescer<AdminLiveKey, Value>,
}

impl AdminLiveCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            swr_window: swr_window_for(ttl),
            slots: Mutex::new(HashMap::new()),
            zero_ttl_flights: InFlightCoalescer::default(),
        }
    }

    pub(crate) fn invalidate(&self) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for cache in slots.values() {
            cache.invalidate();
        }
        slots.clear();
        self.zero_ttl_flights.invalidate();
    }

    pub(crate) async fn get_or_load(
        &self,
        key: AdminLiveKey,
        load: impl Future<Output = Result<Value, DomainError>> + Send + 'static,
    ) -> Result<(Value, bool), DomainError> {
        if self.ttl.is_zero() {
            return self.zero_ttl_flights.get_or_load(key, load).await;
        }
        let slot = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = slots.get(&key) {
                Arc::clone(existing)
            } else {
                if slots.len() >= MAX_ADMIN_LIVE_SLOTS {
                    for cache in slots.values() {
                        cache.invalidate();
                    }
                    slots.clear();
                }
                let fresh = Arc::new(TtlCache::with_swr_window(self.ttl, self.swr_window));
                slots.insert(key, Arc::clone(&fresh));
                fresh
            }
        };
        slot.get_or_load(load).await
    }
}

/// Sanitized, secret-free deployment summary extracted from [`HostConfig`] at startup.
#[derive(Debug, Clone)]
pub(crate) struct AdminOverviewSummary {
    pub bind_ip: String,
    pub bind_port: u16,
    pub trust_proxy_hops: usize,
    pub static_identity_count: usize,
    pub public_dashboard: bool,
    pub public_live_cache_secs: f64,
    pub private_live_cache_secs: f64,
    pub github_login: bool,
    pub github_app_configured: bool,
    pub open_registration: bool,
    pub metacognition: bool,
    pub tier_overrides_count: usize,
    pub tier_override_file_configured: bool,
    pub mcp_lease_ttl_secs: u64,
    pub backend: String,
    pub background_tasks: bool,
    pub pg_max_connections: u32,
}

impl AdminOverviewSummary {
    pub(crate) fn from_config(config: &HostConfig) -> Self {
        Self {
            bind_ip: config.bind.ip().to_string(),
            bind_port: config.bind.port(),
            trust_proxy_hops: config.trust_proxy_hops,
            static_identity_count: config.member_tokens.len()
                + usize::from(config.host_token.is_some()),
            public_dashboard: config.public_dashboard,
            public_live_cache_secs: config.public_live_cache.as_secs_f64(),
            private_live_cache_secs: config.private_live_cache.as_secs_f64(),
            github_login: config.github_login,
            github_app_configured: config.github_client_id.is_some()
                && config.github_client_secret.is_some(),
            open_registration: config.open_registration,
            metacognition: config.metacognition,
            tier_overrides_count: config.tier_overrides.len(),
            tier_override_file_configured: config.tier_overrides_file.is_some(),
            mcp_lease_ttl_secs: config.mcp_lease_ttl.as_secs(),
            backend: config.backend.clone(),
            background_tasks: config.background_tasks,
            pg_max_connections: config.pg_max_connections,
        }
    }

    pub(crate) fn deployment_rows(&self) -> Vec<Value> {
        vec![
            json!(["监听地址", self.bind_ip, "PROOFMESH_RUST_BIND"]),
            json!(["监听端口", self.bind_port, "PROOFMESH_RUST_BIND"]),
            json!([
                "可信代理层数",
                self.trust_proxy_hops,
                "PROOFMESH_TRUST_PROXY_HOPS"
            ]),
            json!([
                "静态身份数（含 Host 令牌）",
                self.static_identity_count,
                "PROOFMESH_RUST_MEMBER_TOKENS / PROOFMESH_TOKEN"
            ]),
            json!([
                "匿名大屏",
                self.public_dashboard,
                "PROOFMESH_RUST_PUBLIC_DASHBOARD"
            ]),
            json!([
                "公开大屏缓存（秒）",
                self.public_live_cache_secs,
                "PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS"
            ]),
            json!([
                "登录态大屏缓存（秒）",
                self.private_live_cache_secs,
                "PROOFMESH_RUST_PRIVATE_LIVE_CACHE_SECS"
            ]),
            json!([
                "GitHub 登录",
                self.github_login,
                "PROOFMESH_RUST_GITHUB_LOGIN"
            ]),
            json!([
                "开放注册",
                self.open_registration,
                "PROOFMESH_OPEN_REGISTRATION"
            ]),
            json!([
                "Planner 元认知监控",
                self.metacognition,
                "PROOFMESH_RUST_METACOGNITION"
            ]),
            json!([
                "模型分级覆盖条数",
                self.tier_overrides_count,
                "PROOFMESH_RUST_TIER_OVERRIDES"
            ]),
            json!([
                "模型分级运行时文件",
                self.tier_override_file_configured,
                "PROOFMESH_RUST_MODEL_TIER_OVERRIDES_FILE"
            ]),
            json!([
                "节点租约（秒）",
                self.mcp_lease_ttl_secs,
                "PROOFMESH_RUST_MCP_LEASE_TTL_SECS"
            ]),
            json!(["验证模式", "remote", "pm-host"]),
            json!(["验证后端", self.backend, "PROOFMESH_RUST_BACKEND"]),
            json!([
                "PostgreSQL 连接池上限",
                self.pg_max_connections,
                "PROOFMESH_RUST_PG_MAX_CONNECTIONS"
            ]),
            json!([
                "后台任务循环",
                self.background_tasks,
                "PROOFMESH_RUST_BACKGROUND_TASKS"
            ]),
            json!(["配置热重载支持", false, "pm-host"]),
        ]
    }
}

/// Dependencies needed by [`RegistryAccountService`] to assemble `GET /api/admin/overview`.
pub(crate) struct AdminOverviewDeps<R> {
    pub summary: AdminOverviewSummary,
    pub operator_settings: Arc<AdminSettingsService<R>>,
    pub github: GitHubAccountService<R>,
    pub admin_live_cache: Arc<AdminLiveCache>,
}

pub(crate) async fn assemble_admin_overview<R, S>(
    deps: &AdminOverviewDeps<R>,
    registry: &Arc<ServiceRegistry<R, S>>,
    auth: &AuthContext,
    now: f64,
    host_started_at: Option<f64>,
    online_window_seconds: f64,
) -> Result<Value, DomainError>
where
    R: AccountAdminRepository
        + ClusterRepository
        + RuntimeSettingsRepository
        + Send
        + Sync
        + 'static,
    S: pm_data::SystemRepository + Send + Sync + 'static,
{
    if !auth.is_host_admin() {
        return Err(DomainError::Forbidden("admin role required".into()));
    }
    let planner_perm = deps.operator_settings.planner_permission().await?;
    let controls = json!([{
        "key": "planner_can_create_tasks",
        "label": "Planner 建题权限",
        "help": "用于成员 Planner，Host 与管理员始终可以建题",
        "value": planner_perm.value,
        "startup": planner_perm.startup,
        "overridden": planner_perm.overridden,
        "version": planner_perm.version,
        "boolean": true,
        "text": false,
        "integer": false,
        "json": false,
        "choices": Value::Null,
        "disabled_choices": [],
    }]);
    let config = json!({
        "metacognition": deps.summary.metacognition,
        "reload_supported": false,
        "reload_status": "unsupported",
        "tier_reload_supported": deps.summary.tier_override_file_configured,
        "tier_reload_status": if deps.summary.tier_override_file_configured { "ready" } else { "unconfigured" },
        "persistent": true,
        "controls": controls,
        "deployment": deps.summary.deployment_rows(),
    });

    let tier_snapshot = registry.live.tier_snapshot();
    let tier_reload = tier_metadata(&tier_snapshot);

    // Coalesce and short-cache `AdminOverview.live` across concurrent admin polls
    // while keeping `config`, `tier_reload`, `broadcasts`, `github`, and
    // `maintenance` strictly fresh on every request.
    let live_started = std::time::Instant::now();
    let live_key = AdminLiveKey {
        tier_digest: tier_snapshot.digest.clone(),
        online_window_bits: online_window_seconds.to_bits(),
        host_started_bits: host_started_at.map(f64::to_bits),
    };
    let live_registry = Arc::clone(registry);
    let canonical_admin = AuthContext {
        member_id: None,
        roles: BTreeSet::from(["admin".to_string()]),
        primary_role: Some("admin".to_string()),
        ..Default::default()
    };
    let (live, live_hit) = deps
        .admin_live_cache
        .get_or_load(live_key, async move {
            live_registry
                .live
                .admin_live_summary(
                    &canonical_admin,
                    now,
                    host_started_at,
                    online_window_seconds,
                )
                .await
        })
        .await?;
    let live_ttl_secs = deps.admin_live_cache.ttl.as_secs_f64();
    let live_mode = if live_ttl_secs > 0.0 {
        "admin_live_cache"
    } else {
        "admin_live_singleflight"
    };
    emit_live_cache_checkpoint(live_started, live_hit, live_ttl_secs, live_mode);
    let broadcasts = registry.live.broadcasts_overview(now).await?;
    let maintenance = registry.live.maintenance_state().await?;

    let github = if deps.summary.github_login && deps.summary.github_app_configured {
        match deps.github.manage_github(json!({}), now).await {
            Ok(report) => report,
            Err(DomainError::NotFound(_)) => Value::Null,
            Err(err) => return Err(err),
        }
    } else {
        Value::Null
    };

    let mut payload = json!({
        "config": config,
        "tier_reload": tier_reload,
        "live": live,
        "gateway": Value::Null,
        "broadcasts": broadcasts,
        "github": github,
        "maintenance": {
            "enabled": maintenance.enabled,
            "updated_at": maintenance.updated_at,
        },
    });
    registry.live.redact_value(&mut payload);
    Ok(payload)
}
