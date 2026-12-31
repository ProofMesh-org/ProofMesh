use std::fmt;

use pm_domain::{RuntimeEndpoints, RuntimeInfo, HOST_VERSION, SERVICE_NAME};
use pm_service::auth::{StaticMember, StaticTokenConfig};

use super::{HostConfig, StaticMemberToken};

pub(crate) fn runtime_info(config: &HostConfig) -> RuntimeInfo {
    RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: config.backend.clone(),
        verifier_mode: "remote".to_string(),
        public_dashboard: config.public_dashboard,
        auth_required: true,
        github_login: config.github_login,
        endpoints: RuntimeEndpoints::default(),
    }
}

pub(crate) fn token_config(config: &HostConfig) -> StaticTokenConfig {
    let members = config
        .member_tokens
        .iter()
        .map(|entry| {
            (
                entry.token.clone(),
                StaticMember {
                    member_id: entry.member_id.clone(),
                    roles: entry.roles.clone(),
                },
            )
        })
        .collect();
    StaticTokenConfig {
        host_token: config.host_token.clone(),
        members,
        public_dashboard: config.public_dashboard,
        github_login: config.github_login,
    }
}

impl fmt::Debug for StaticMemberToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticMemberToken")
            .field("member_id", &self.member_id)
            .field("token", &"[REDACTED]")
            .field("roles", &self.roles)
            .finish()
    }
}

impl fmt::Debug for HostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostConfig")
            .field("bind", &self.bind)
            .field(
                "database_url",
                &self.database_url.as_ref().map(|_| "[REDACTED]"),
            )
            .field("trust_proxy_hops", &self.trust_proxy_hops)
            .field("routes", &self.routes)
            .field("timeout", &self.timeout)
            .field("traffic", &self.traffic)
            .field("public_live_cache", &self.public_live_cache)
            .field("private_live_cache", &self.private_live_cache)
            .field("l1_sandbox", &self.l1_sandbox)
            .field("unsafe_host_l1", &self.unsafe_host_l1)
            .field("tier_overrides", &self.tier_overrides)
            .field("member_tier_overrides", &self.member_tier_overrides)
            .field("tier_file_configured", &self.tier_overrides_file.is_some())
            .field("allow_unwired", &self.allow_unwired)
            .field("metacognition", &self.metacognition)
            .field("client_artifacts_hosted", &self.client_artifacts_hosted)
            .field("installer_origin", &self.installer_origin)
            .field("installer_channel", &self.installer_channel)
            .field("build_commit", &self.build_commit)
            .field("deployed_at", &self.deployed_at)
            .field("github_login", &self.github_login)
            .field("open_registration", &self.open_registration)
            .field("github_origin", &self.github_origin)
            .field("github_client_id", &self.github_client_id)
            .field(
                "github_client_secret",
                &self.github_client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("public_dashboard", &self.public_dashboard)
            .field(
                "host_token",
                &self.host_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("member_tokens", &self.member_tokens)
            .field("pg_schema", &self.pg_schema)
            .field("pg_max_connections", &self.pg_max_connections)
            .field("pg_read_max_connections", &self.pg_read_max_connections)
            .field("pg_statement_timeout", &self.pg_statement_timeout)
            .field("backend", &self.backend)
            .field("reclaim_interval", &self.reclaim_interval)
            .field("background_tasks", &self.background_tasks)
            .field(
                "background_lock_configured",
                &self.background_lock_file.is_some(),
            )
            .field("mcp_lease_ttl", &self.mcp_lease_ttl)
            .field(
                "lease_reclaim_cooldown_secs",
                &self.lease_reclaim_cooldown_secs,
            )
            .field("lease_preemption_enabled", &self.lease_preemption_enabled)
            .field(
                "lease_preemption_hold_threshold_secs",
                &self.lease_preemption_hold_threshold_secs,
            )
            .field(
                "lease_preemption_grace_secs",
                &self.lease_preemption_grace_secs,
            )
            .field(
                "lease_preemption_claim_window_secs",
                &self.lease_preemption_claim_window_secs,
            )
            .field("dispatch_guard_ttl", &self.dispatch_guard_ttl)
            .field(
                "max_active_leases_per_member",
                &self.max_active_leases_per_member,
            )
            .field(
                "max_active_leases_per_planner",
                &self.max_active_leases_per_planner,
            )
            .field(
                "pmev_max_member_large_inflight",
                &self.pmev_max_member_large_inflight,
            )
            .field(
                "pmev_max_global_dag_inflight",
                &self.pmev_max_global_dag_inflight,
            )
            .field("planner_can_create_tasks", &self.planner_can_create_tasks)
            .field("external_verifier", &self.external_verifier)
            .field(
                "router_notifications",
                &self.verifier_router_terminal_token.is_some(),
            )
            .field("delivery_verifiers", &self.delivery_verifiers)
            .field(
                "verifier_quarantine_token",
                &self
                    .verifier_quarantine_token
                    .as_ref()
                    .map(|_| "[REDACTED]"),
            )
            .field("formal_compute_enabled", &self.formal_compute.is_some())
            .field("multi_merge", &self.multi_merge)
            .finish()
    }
}
