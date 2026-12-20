//! Aggregated `GET /api/admin/overview` assembly in the `pm-host` composition root (#1003).
//!
//! Keeps deployment configuration strictly sanitized: no database DSN, host/member
//! credentials, or GitHub OAuth secrets are ever stored in [`AdminOverviewSummary`]
//! or serialized into the overview payload.

use super::*;
use pm_domain::goldbach_policy::DEFAULT_FOCUS_LIMIT;
use pm_service::RuntimeSettingsService;
use serde_json::json;

/// Sanitized, secret-free deployment summary extracted from [`HostConfig`] at startup.
#[derive(Debug, Clone)]
pub(crate) struct AdminOverviewSummary {
    pub bind_ip: String,
    pub bind_port: u16,
    pub trust_proxy_hops: usize,
    pub static_identity_count: usize,
    pub public_dashboard: bool,
    pub public_live_cache_secs: f64,
    pub github_login: bool,
    pub github_app_configured: bool,
    pub open_registration: bool,
    pub metacognition: bool,
    pub tier_overrides_count: usize,
    pub mcp_lease_ttl_secs: u64,
    pub backend: String,
    pub job_lease_ttl_secs: u64,
    pub worker_stale_secs: u64,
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
            github_login: config.github_login,
            github_app_configured: config.github_client_id.is_some()
                && config.github_client_secret.is_some(),
            open_registration: config.open_registration,
            metacognition: config.metacognition,
            tier_overrides_count: config.tier_overrides.len(),
            mcp_lease_ttl_secs: config.mcp_lease_ttl.as_secs(),
            backend: config.backend.clone(),
            job_lease_ttl_secs: config.job_lease_ttl.as_secs(),
            worker_stale_secs: config.worker_stale_window.as_secs(),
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
                "节点租约（秒）",
                self.mcp_lease_ttl_secs,
                "PROOFMESH_RUST_MCP_LEASE_TTL_SECS"
            ]),
            json!(["验证模式", "remote", "pm-host"]),
            json!(["验证后端", self.backend, "PROOFMESH_RUST_BACKEND"]),
            json!([
                "验证作业租约（秒）",
                self.job_lease_ttl_secs,
                "PROOFMESH_RUST_JOB_LEASE_TTL_SECS"
            ]),
            json!([
                "Worker 心跳过期（秒）",
                self.worker_stale_secs,
                "PROOFMESH_RUST_WORKER_STALE_SECS"
            ]),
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
    pub runtime_settings: RuntimeSettingsService<R>,
    pub operator_settings: Arc<AdminSettingsService<R>>,
    pub device_flow: Arc<dyn DeviceFlowControlService>,
    pub gateway: Arc<dyn GoldbachGatewaySurface>,
}

pub(crate) async fn assemble_admin_overview<R, S>(
    deps: &AdminOverviewDeps<R>,
    registry: &ServiceRegistry<R, S>,
    auth: &AuthContext,
    now: f64,
    host_started_at: Option<f64>,
    online_window_seconds: f64,
) -> Result<Value, DomainError>
where
    R: ClusterRepository + RuntimeSettingsRepository + Send + Sync + 'static,
    S: pm_data::SystemRepository + Send + Sync + 'static,
{
    let planner_perm = deps.operator_settings.planner_permission().await?;
    let goldbach_focus = match deps
        .runtime_settings
        .goldbach_policy_snapshot(DEFAULT_FOCUS_LIMIT)
        .await
    {
        Ok(snapshot) => json!(snapshot),
        Err(_) => json!({
            "editable": false,
            "registered": false,
            "candidates": [],
            "overridden": false,
            "error": "无法读取攻关配置。请检查数据库状态及读取权限。",
            "value": pm_domain::GoldbachPolicyValue::default(),
        }),
    };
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
        "persistent": true,
        "goldbach_focus": goldbach_focus,
        "controls": controls,
        "deployment": deps.summary.deployment_rows(),
    });

    let live = registry
        .live
        .admin_live_summary(auth, now, host_started_at, online_window_seconds)
        .await?;
    let broadcasts = registry.live.broadcasts_overview(now).await?;
    let maintenance = registry.live.maintenance_state().await?;
    let gateway = deps.gateway.latest_gateway_report();

    let actor = auth.member_id.as_deref().unwrap_or("host");
    let github = if deps.summary.github_login && deps.summary.github_app_configured {
        match deps
            .device_flow
            .manage_github(actor, "", json!({}), now)
            .await
        {
            Ok(report) => report,
            Err(DomainError::NotFound(_)) => Value::Null,
            Err(err) => return Err(err),
        }
    } else {
        Value::Null
    };

    let mut payload = json!({
        "config": config,
        "live": live,
        "gateway": gateway,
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
