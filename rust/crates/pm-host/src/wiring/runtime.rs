use super::*;

/// Builds the full service graph, router, and optional Phase 2 background tasks
/// (single-active `LeaseReclaimer` and opt-in loops).
pub async fn build_host_runtime(
    config: &HostConfig,
    #[cfg(unix)] event_archive: Option<Arc<std::sync::Mutex<pm_host::archive::Archive>>>,
) -> Result<HostRuntime, String> {
    build_with_github(
        config,
        #[cfg(unix)]
        event_archive,
        None,
    )
    .await
}

async fn build_with_github(
    config: &HostConfig,
    #[cfg(unix)] event_archive: Option<Arc<std::sync::Mutex<pm_host::archive::Archive>>>,
    github: Option<Arc<dyn GitHubWebApi>>,
) -> Result<HostRuntime, String> {
    #[cfg(unix)]
    if event_archive.is_some() && (!config.background_tasks || config.database_url.is_none()) {
        return Err("event consumer requires PostgreSQL and background tasks".into());
    }
    let router_telemetry = Arc::new(RouterTelemetry::new());

    let wired = match &config.database_url {
        Some(dsn) => {
            let mcp_config = load_mcp_config(config)?;
            let pool_cfg = pool_config(config, dsn);
            let pool = if config.pg_schema.is_some() {
                PgPoolHandle::connect_isolated(&pool_cfg).await
            } else {
                PgPoolHandle::connect(&pool_cfg).await
            }
            .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let channel = queue_channel_for_schema(config.pg_schema.as_deref());
            let repositories = PgRepositories::new(pool.clone()).with_notify_channel(channel);
            verify_startup_schema_migrations(repositories.clone()).await?;
            let system = PgSystemRepository::new(pool.clone(), runtime_info(config));
            let tokens = token_config(config);
            let mut reserved_members = Vec::new();
            let mut static_identities = Vec::new();
            for member in tokens.members.values() {
                reserved_members.push(member.member_id.clone());
                let role = member
                    .roles
                    .iter()
                    .find(|role| !pm_domain::is_verifier_role(role))
                    .or_else(|| member.roles.first())
                    .cloned()
                    .unwrap_or_else(|| "prover".into());
                static_identities.push((role, member.roles.clone(), member.member_id.clone()));
            }
            // Shared in-memory MCP presence TTL tracker (#1093): MCP heartbeats
            // and live dashboard snapshots observe the same map without PG writes.
            let presence_tracker = Arc::new(pm_service::presence::PresenceTracker::default());
            let sync_health_svc = config
                .routes
                .contains(&pm_router::RouteGroup::SyncHealth)
                .then(|| Arc::new(SyncHealthService::new(Arc::new(repositories.clone()))));
            let reflux_congestion_svc = config
                .routes
                .contains(&pm_router::RouteGroup::RefluxCongestion)
                .then(|| Arc::new(RefluxCongestionService::new(Arc::new(repositories.clone()))));
            let task_breaker_svc = config
                .routes
                .contains(&pm_router::RouteGroup::TaskBreaker)
                .then(|| Arc::new(TaskBreakerService::new(Arc::new(repositories.clone()))));
            let mut registry = ServiceRegistry::new(
                repositories.clone(),
                system,
                tokens.clone(),
                TierConfig {
                    tier_overrides: config.tier_overrides.clone(),
                    member_tier_overrides: config.member_tier_overrides.clone(),
                },
            )
            .with_presence_tracker(presence_tracker.clone());
            if let Some(svc) = sync_health_svc {
                registry = registry.with_sync_health(svc);
            }
            if let Some(svc) = reflux_congestion_svc.clone() {
                registry = registry.with_reflux_congestion(svc);
            }
            if let Some(svc) = task_breaker_svc.clone() {
                registry = registry.with_task_breaker(svc);
            }
            if let Some(trusted) = config
                .external_verifier
                .as_ref()
                .and_then(|ext| ext.trusted.as_ref())
            {
                registry = registry
                    .with_trusted_verifier_stats(trusted.url.clone(), trusted.submit_token.clone());
            }
            for (_, ext) in &config.delivery_verifiers {
                if let Some(trusted) = &ext.trusted {
                    registry = registry.with_trusted_verifier_stats(
                        trusted.url.clone(),
                        trusted.submit_token.clone(),
                    );
                }
            }
            let verifier_pool_client = registry.live.verifier_pool_client();
            let live_import_evidence: Option<Arc<dyn pm_service::workbench::ImportEvidence>> =
                verifier_pool_client.as_ref().map(|pool| {
                    Arc::new(pool.import_evidence()) as Arc<dyn pm_service::workbench::ImportEvidence>
                });
            if let Some(evidence) = live_import_evidence.clone() {
                registry = registry.with_import_evidence(evidence);
            }
            let registry = Arc::new(registry);
            let operator_settings = Arc::new(AdminSettingsService::new(
                repositories.clone(),
                config.planner_can_create_tasks,
            ));
            let host_settings: Arc<dyn SettingsControlService> =
                Arc::new(HostSettingsService::new(operator_settings.clone()));
            let read = Arc::new(
                RegistryService::new(
                    registry.clone(),
                    config.public_live_cache,
                    HealthExtras {
                        l1_sandbox: config.l1_sandbox.clone(),
                        unsafe_host_l1: config.unsafe_host_l1,
                        metacognition: config.metacognition,
                    },
                )
                .with_settings(host_settings.clone()),
            );

            let verifier_bridge = match config.external_verifier.clone() {
                Some(ext_cfg) => {
                    let interval = ext_cfg.reconcile_interval;
                    let client = pm_service::verifier::HttpExternalVerifier::new(ext_cfg)?;
                    let bridge = Arc::new(pm_service::verifier::ExternalVerifierBridge::new(
                        repositories.clone(),
                        Arc::new(client),
                    ));
                    let wake = Arc::new(tokio::sync::Notify::new());
                    Some((bridge, interval, wake))
                }
                None => None,
            };

            // Build all clients before spawning any task. Dedicated sweeps
            // prevent a stopped heavy queue from blocking L1 or MCP polling.
            let mut delivery_bridges = Vec::new();
            let mut project_wakes: BTreeMap<String, Vec<Arc<tokio::sync::Notify>>> =
                BTreeMap::new();
            for (project, ext) in &config.delivery_verifiers {
                let client = pm_service::verifier::HttpExternalVerifier::new(ext.clone())?;
                let bridge = pm_service::verifier::ExternalVerifierBridge::new(
                    repositories.clone(),
                    Arc::new(client),
                )
                .for_delivery_project(project.clone());
                let wake = Arc::new(tokio::sync::Notify::new());
                project_wakes
                    .entry(project.clone())
                    .or_default()
                    .push(wake.clone());
                delivery_bridges.push((Arc::new(bridge), ext.reconcile_interval, wake));
            }

            let host_telemetry = Arc::new(HostTelemetry::new(
                router_telemetry.clone(),
                Some(pool.clone()),
            ));
            let background = if config.background_tasks {
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let mut handles = Vec::new();
                #[cfg(unix)]
                let consumer = event_archive.map(|sink| {
                    let outbox = pm_service::EventOutboxService::new(Arc::new(repositories.clone()));
                    let mut stop = shutdown_rx.clone();
                    tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                _ = stop.changed() => break,
                                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                            }
                            if pm_host::archive::delivery::drain_batch(&outbox, sink.clone(), 32)
                                .await
                                .is_err()
                            {
                                tracing::warn!("event outbox batch failed");
                            }
                        }
                    })
                });
                let reclaimer_handle = spawn_reclaimer_loop(
                    repositories.clone(),
                    config.reclaim_interval,
                    host_telemetry.clone(),
                    shutdown_rx.clone(),
                );
                handles.push(reclaimer_handle);
                // #726 slice 2: reflux congestion pass; gated on RouteGroup::RefluxCongestion
                // and runtime_settings `reflux_congestion_enabled` switch (`C-068`).
                if let Some(svc) = reflux_congestion_svc {
                    handles.push(spawn_reflux_congestion_loop(
                        svc,
                        Duration::from_secs(300),
                        shutdown_rx.clone(),
                    ));
                }
                // #726 slice 3: task-breaker pass; gated on RouteGroup::TaskBreaker
                // and runtime_settings `task_breaker_enabled` switch (`C-068`).
                if let Some(svc) = task_breaker_svc {
                    handles.push(spawn_task_breaker_loop(
                        svc,
                        Duration::from_secs(300),
                        shutdown_rx.clone(),
                    ));
                }
                if let Some((ref bridge, interval, ref wake)) = verifier_bridge {
                    // Full-file checks must not delay leaf or delivery reconciliation.
                    let merger = bridge.clone();
                    let mut stop = shutdown_rx.clone();
                    handles.push(tokio::spawn(async move {
                        let mut cursor = String::new();
                        let mut timer = tokio::time::interval(Duration::from_secs(5));
                        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        loop {
                            tokio::select! {
                                _ = stop.changed() => break,
                                _ = timer.tick() => {}
                            }
                            if let Err(error) = merger.reconcile_merge(&mut cursor).await {
                                tracing::warn!(%error,"full-file verifier reconciliation failed");
                            }
                        }
                    }));
                    handles.push(spawn_verifier_reconciler_loop(
                        bridge.clone(),
                        interval,
                        wake.clone(),
                        shutdown_rx.clone(),
                    ));
                }
                for (bridge, interval, wake) in delivery_bridges {
                    handles.push(spawn_verifier_reconciler_loop(
                        bridge,
                        interval,
                        wake,
                        shutdown_rx.clone(),
                    ));
                }
                if let Some(pool_client) = verifier_pool_client.clone() {
                    let mut stop = shutdown_rx.clone();
                    handles.push(tokio::spawn(async move {
                        tokio::select! {
                            _ = stop.changed() => return,
                            _ = pool_client.refresh_import_evidence() => {}
                        }
                        let mut timer = tokio::time::interval(Duration::from_secs(5));
                        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        timer.tick().await;
                        loop {
                            tokio::select! {
                                _ = stop.changed() => break,
                                _ = timer.tick() => {}
                            }
                            if *stop.borrow() {
                                break;
                            }
                            pool_client.refresh_import_evidence().await;
                        }
                    }));
                }
                #[cfg(unix)]
                let handles = handles.into_iter().chain(consumer).collect();
                BackgroundTasks::new(shutdown_tx, handles)
            } else {
                if verifier_bridge.is_some() || !delivery_bridges.is_empty() {
                    tracing::warn!(
                        "external ProofMesh-Verifier is configured but PROOFMESH_RUST_BACKGROUND_TASKS=false; v4 delivery verifications and background MCP reconciliation will not run"
                    );
                }
                BackgroundTasks::empty()
            };

            let metrics_svc = MetricsExportService::new();
            let auth_svc = Arc::new(AuthService::new(repositories.clone(), tokens));
            let metrics: Arc<dyn MetricsService> =
                Arc::new(HostMetricsService::new(metrics_svc, host_telemetry));

            let mut planner_tools =
                RepositoryPlannerTools::new(repositories.clone(), &config.backend)
                    .with_workbench(registry.workbench.clone())
                    .with_leaderboard_context(
                        registry
                            .live
                            .leaderboard_context(pm_router::DEFAULT_ONLINE_WINDOW_SECONDS),
                    )
                    .with_verifier_pool(registry.live.verifier_pool_client());
            if let Some((ref bridge, _, _)) = verifier_bridge {
                planner_tools = planner_tools.with_external_verifier(bridge.clone());
            }
            let mut mcp_config = mcp_config.with_planner_tools(Arc::new(planner_tools));
            if let Some((ref bridge, _, _)) = verifier_bridge {
                mcp_config = mcp_config.with_external_verifier(bridge.clone());
                mcp_config.native_decomposition = config.background_tasks
                    && config
                        .external_verifier
                        .as_ref()
                        .is_some_and(|ext| ext.trusted.is_some());
            }
            mcp_config.model_tiers = registry.live.model_tier_catalog();
            mcp_config = mcp_config.with_presence_tracker(presence_tracker);
            if let Some(evidence) = live_import_evidence {
                mcp_config = mcp_config.with_import_evidence(evidence);
            }
            let mcp_svc = Arc::new(McpService::new(repositories.clone(), mcp_config));
            let mcp: Arc<dyn McpControlService> = Arc::new(HostMcpService::new(
                auth_svc.clone(),
                mcp_svc,
                operator_settings.clone(),
            ));

            let mut web: Option<Arc<dyn WebFlow>> = None;
            if let (Some(client_id), Some(secret)) = (
                config.github_client_id.as_deref(),
                config.github_client_secret.as_deref(),
            ) {
                if config.github_login {
                    if let Some(origin) = config.github_origin.as_deref() {
                        let api: Arc<dyn GitHubWebApi> = match github {
                            Some(custom) => custom,
                            None => Arc::new(
                                GitHubOAuthClient::new(client_id)
                                    .map_err(|_| "cannot initialize the GitHub OAuth client")?,
                            ),
                        };
                        let service = GitHubWebService::new(
                            repositories.clone(),
                            api,
                            client_id,
                            secret,
                            origin,
                        )?
                        .with_reserved_members(reserved_members)
                        .with_open_registration(config.open_registration);
                        web = Some(Arc::new(service));
                    }
                }
            }
            let gateway_svc =
                GoldbachGatewayService::new(repositories.clone(), repositories.clone(), false);
            let _ = gateway_svc.load_latest_gateway_report().await;
            let gateway: Arc<dyn GoldbachGatewaySurface> = Arc::new(gateway_svc);
            let account = Arc::new(RegistryAccountService::new(
                repositories.clone(),
                config.max_active_leases_per_member.unwrap_or(4),
                static_identities,
                registry,
                AdminOverviewDeps {
                    summary: AdminOverviewSummary::from_config(config),
                    runtime_settings: pm_service::RuntimeSettingsService::new(repositories.clone()),
                    operator_settings: operator_settings.clone(),
                    github: GitHubAccountService::new(repositories.clone()),
                    gateway: gateway.clone(),
                },
                read.public_live_cache.clone(),
            ));
            let mut projects_svc = pm_service::projects::ProjectService::new(
                repositories.clone(),
                operator_settings.clone(),
                config.mcp_lease_ttl,
                config.dispatch_guard_ttl,
            );
            let external_verifier_runtime: Option<
                Arc<dyn pm_service::verifier::ExternalVerifierRuntime>,
            > = verifier_bridge.as_ref().map(|(bridge, _, _)| {
                bridge.clone() as Arc<dyn pm_service::verifier::ExternalVerifierRuntime>
            });
            let default_wake = verifier_bridge.map(|(_, _, wake)| wake);
            if default_wake.is_some() || !project_wakes.is_empty() {
                projects_svc = projects_svc.with_on_delivery_submitted(Arc::new(
                    move |project_id: &str| {
                        if let Some(wakes) = project_wakes.get(project_id) {
                            for wake in wakes {
                                wake.notify_one();
                            }
                        }
                        if let Some(wake) = &default_wake {
                            wake.notify_one();
                        }
                    },
                ));
            }
            let projects = Arc::new(projects_svc);
            let planner_svc = Arc::new(
                PlannerWriteService::new(repositories)
                    .with_planner_can_create_tasks(config.planner_can_create_tasks)
                    .with_external_verifier_opt(external_verifier_runtime),
            );
            let planner: Arc<dyn PlannerControlService> = Arc::new(HostPlannerService::new(
                auth_svc,
                planner_svc,
                gateway,
                config.backend.clone(),
            ));

            WiredServices {
                projects: Some(projects),
                web,
                read,
                account,
                metrics: Some(metrics),
                mcp: Some(mcp),
                planner: Some(planner),
                settings: Some(host_settings),
                background,
            }
        }
        None if config.allow_unwired => WiredServices {
            projects: None,
            web: None,
            read: Arc::new(UnwiredReadService),
            account: Arc::new(UnwiredAccountControlService),
            metrics: None,
            mcp: None,
            planner: None,
            settings: None,
            background: BackgroundTasks::empty(),
        },
        None => {
            return Err(
                "PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into(),
            );
        }
    };

    let installer_origin = config.installer_origin.clone().or_else(|| {
        config
            .client_artifacts_hosted
            .then(|| {
                config
                    .github_origin
                    .as_deref()
                    .and_then(pm_domain::sanitize_origin)
            })
            .flatten()
    });
    let state = AppState::new(wired.read)
        .with_projects(wired.projects)
        .with_github_web(wired.web)
        .with_traffic(config.traffic)
        .with_account_service(wired.account)
        .with_trust_proxy_hops(config.trust_proxy_hops)
        .with_metrics_service(wired.metrics)
        .with_mcp_service(wired.mcp)
        .with_planner_service(wired.planner)
        .with_settings_service(wired.settings)
        .with_verifier_quarantine_token(config.verifier_quarantine_token.clone())
        .with_telemetry(router_telemetry)
        .with_routes(config.routes.clone())
        .with_timeout(config.timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
            open_registration: config.github_login.then_some(config.open_registration),
            installer_origin,
            build_commit: config.build_commit.clone(),
            deployed_at: config.deployed_at.clone(),
            verifier_pool_enabled: !config.delivery_verifiers.is_empty()
                || config
                    .external_verifier
                    .as_ref()
                    .is_some_and(|ext| ext.trusted.is_some()),
        })
        .with_host_started_at(Some(now_seconds()));
    Ok(HostRuntime {
        router: build_router(state),
        background: wired.background,
    })
}

#[cfg(test)]
pub async fn build_host_router(config: &HostConfig) -> Result<Router, String> {
    build_host_runtime(
        config,
        #[cfg(unix)]
        None,
    )
    .await
    .map(|runtime| runtime.router)
}

#[cfg(test)]
pub async fn build_host_router_with_github(
    config: &HostConfig,
    github: Arc<dyn GitHubWebApi>,
) -> Result<Router, String> {
    build_with_github(
        config,
        #[cfg(unix)]
        None,
        Some(github),
    )
    .await
    .map(|runtime| runtime.router)
}
