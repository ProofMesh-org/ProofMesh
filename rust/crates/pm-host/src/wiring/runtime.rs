use super::*;

/// Builds the full service graph, router, and optional Phase 2 background tasks
/// (single-active `LeaseReclaimer` + `PgQueueNotifier`).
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

pub(crate) async fn build_with_github(
    config: &HostConfig,
    #[cfg(unix)] event_archive: Option<Arc<std::sync::Mutex<pm_host::archive::Archive>>>,
    github: Option<Arc<dyn GitHubWebApi>>,
) -> Result<HostRuntime, String> {
    #[cfg(unix)]
    if event_archive.is_some() && (!config.background_tasks || config.database_url.is_none()) {
        return Err("event consumer requires PostgreSQL and background tasks".into());
    }
    // Validate the upstream before opening a pool so a typo cannot cost a
    // database connection attempt first.
    let fallback: Option<Arc<dyn FallbackHandler>> = match &config.fallback_upstream {
        Some(raw) => Some(Arc::new(ProxyFallback::new(Upstream::parse(raw)?))),
        None => None,
    };
    let router_telemetry = Arc::new(RouterTelemetry::new());

    let wired = match &config.database_url {
        Some(dsn) => {
            let mcp_config = load_mcp_config(config)?;
            let baseline_policy = config
                .verifier_baseline_policy
                .as_deref()
                .map(std::fs::read_to_string)
                .transpose()
                .map_err(|err| {
                    format!("failed to read PROOFMESH_VERIFIER_BASELINE_POLICY: {err}")
                })?;
            let pool = PgPoolHandle::connect(&pool_config(config, dsn))
                .await
                .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let channel = queue_channel_for_schema(config.pg_schema.as_deref());
            let repositories = PgRepositories::new(pool.clone())
                .with_notify_channel(channel.clone())
                .with_native_verification(config.runs_native_verification());
            verify_startup_schema_migrations(repositories.clone()).await?;
            let system = PgSystemRepository::new(pool.clone(), runtime_info(config));
            let tokens = token_config(config);
            let legacy = tokens
                .members
                .iter()
                .map(|(token, m)| {
                    (
                        pm_service::account::sha256_hex(token),
                        (m.member_id.clone(), m.roles.clone()),
                    )
                })
                .collect();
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
            let registry = Arc::new(
                ServiceRegistry::new(
                    repositories.clone(),
                    system,
                    tokens.clone(),
                    TierConfig {
                        tier_overrides: config.tier_overrides.clone(),
                        member_tier_overrides: config.member_tier_overrides.clone(),
                    },
                )
                .with_patrol(Arc::new(repositories.clone()))
                .with_sync_health(Arc::new(repositories.clone()))
                .with_reflux_congestion(Arc::new(repositories.clone()))
                .with_task_breaker(Arc::new(repositories.clone())),
            );
            let read: Arc<dyn ReadService> = Arc::new(RegistryService::new(
                registry.clone(),
                config.public_live_cache,
                HealthExtras {
                    l1_sandbox: config.l1_sandbox.clone(),
                    unsafe_host_l1: config.unsafe_host_l1,
                    metacognition: config.metacognition,
                },
            ));

            let host_telemetry = Arc::new(HostTelemetry::new(
                router_telemetry.clone(),
                Some(pool.clone()),
            ));
            let (queue_wakeup, background) = if config.background_tasks {
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let mut handles = Vec::new();
                // Always drain previously dispatched native jobs, including after
                // switching back to a compatibility upstream.
                let runner = repositories.clone();
                let mut stop = shutdown_rx.clone();
                handles.push(tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = stop.changed() => break,
                            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                        }
                        for _ in 0..32 {
                            match runner.settle_native_verification(now_seconds()).await {
                                Ok(true) => (),
                                Ok(false) => break,
                                Err(error) => {
                                    tracing::warn!(%error, "native verification settlement failed");
                                    break;
                                }
                            }
                        }
                    }
                }));
                // LISTEN pins a connection until shutdown. A single-slot pool
                // must remain available for requests and timer-driven sweeps.
                let queue_wakeup = if config.pg_max_connections > 1 {
                    let (wakeup_tx, _) = broadcast::channel::<()>(64);
                    handles.push(spawn_queue_notifier_loop(
                        pool.clone(),
                        channel,
                        config.queue_poll_interval,
                        wakeup_tx.clone(),
                        host_telemetry.clone(),
                        shutdown_rx.clone(),
                    ));
                    Some(wakeup_tx)
                } else {
                    tracing::warn!(
                        "one PostgreSQL connection configured; using queue polling without LISTEN"
                    );
                    None
                };
                #[cfg(unix)]
                let consumer = event_archive.map(|sink| {
                    let db = pool.clone();
                    let mut stop = shutdown_rx.clone();
                    tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                _ = stop.changed() => break,
                                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                            }
                            if pm_host::archive::delivery::drain_batch(&db, sink.clone(), 32)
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
                if let Some(interval) = config.patrol_interval {
                    tracing::info!(
                        interval_secs = interval.as_secs(),
                        "background result patrol loop enabled (#642)"
                    );
                    handles.push(spawn_patrol_loop(
                        repositories.clone(),
                        interval,
                        shutdown_rx.clone(),
                    ));
                }
                // #726 slice 2: reflux congestion pass; the loop itself is
                // opt-in via the `reflux_congestion_enabled` switch.
                handles.push(spawn_reflux_congestion_loop(
                    pool.clone(),
                    Duration::from_secs(300),
                    shutdown_rx.clone(),
                ));
                // #726 slice 3: task-breaker pass; the loop itself is opt-in
                // via the `task_breaker_enabled` switch.
                handles.push(spawn_task_breaker_loop(
                    pool.clone(),
                    Duration::from_secs(300),
                    shutdown_rx.clone(),
                ));
                // #726 slice 4: read-only full gaps snapshot auto import. The
                // loop itself is opt-in via `goldbach_auto_import_enabled`;
                // this mount only refreshes discovery health when it runs.
                match (
                    config.goldbach_auto_import_interval,
                    config.goldbach_gaps_file.clone(),
                ) {
                    (Some(interval), Some(gaps_file)) => {
                        tracing::info!(
                            interval_secs = interval.as_secs(),
                            "background goldbach auto import loop enabled (#726 slice 4)"
                        );
                        handles.push(spawn_goldbach_auto_import_loop(
                            pool.clone(),
                            gaps_file,
                            config.goldbach_gaps_revision.clone(),
                            config.goldbach_auto_import_policy.clone(),
                            interval,
                            shutdown_rx.clone(),
                        ));
                    }
                    (None, None) => {}
                    _ => {
                        tracing::warn!(
                            "goldbach auto import loop requires both \
                             PROOFMESH_RUST_GOLDBACH_GAPS_FILE and \
                             PROOFMESH_RUST_GOLDBACH_IMPORT_INTERVAL_SECS; loop not started"
                        );
                    }
                }
                // #507 transport: report staged problem passes to the
                // mainboard receiver; the loop itself is opt-in via the
                // `goldbach_report_enabled` switch.
                handles.push(spawn_proofmesh_report_loop(
                    pool.clone(),
                    Duration::from_secs(300),
                    shutdown_rx.clone(),
                ));
                // #507: accepted-status poller (opt-in; hook switch inside).
                #[cfg(unix)]
                if let (Some(interval), Some(state_dir), Some(cli)) = (
                    config.goldbach_accepted_interval,
                    config.goldbach_state_dir.clone(),
                    config.goldbach_cli.clone(),
                ) {
                    tracing::info!(
                        interval_secs = interval.as_secs(),
                        "background goldbach accepted-status loop enabled (#507)"
                    );
                    handles.push(spawn_goldbach_accepted_status_loop(
                        pool.clone(),
                        cli,
                        state_dir,
                        config.goldbach_site.clone(),
                        interval,
                        shutdown_rx.clone(),
                    ));
                }
                #[cfg(unix)]
                if let Some(interval) = config.goldbach_sync_interval {
                    match &config.goldbach_cli {
                        Some(cli) => match PublicReader::new(cli.clone(), &config.goldbach_site) {
                            Ok(reader) => {
                                tracing::info!(
                                    interval_secs = interval.as_secs(),
                                    "background goldbach gap discovery loop enabled (#726)"
                                );
                                handles.push(spawn_goldbach_sync_scan_loop(
                                    pool.clone(),
                                    reader,
                                    interval,
                                    config.goldbach_sync_staging_allow.clone(),
                                    shutdown_rx.clone(),
                                ));
                            }
                            Err(_) => {
                                tracing::warn!(
                                    "PROOFMESH_RUST_GOLDBACH_CLI is not a usable trusted CLI \
                                     (absolute existing file, see docs/GOLDBACH_SYNC_RECOVERY.md); \
                                     goldbach gap discovery loop not started"
                                );
                            }
                        },
                        None => {
                            tracing::warn!(
                                interval_secs = interval.as_secs(),
                                "PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS is set but \
                                 PROOFMESH_RUST_GOLDBACH_CLI is missing; goldbach gap discovery \
                                 loop not started"
                            );
                        }
                    }
                }
                #[cfg(unix)]
                let handles = handles.into_iter().chain(consumer).collect();
                (queue_wakeup, BackgroundTasks::new(shutdown_tx, handles))
            } else {
                if let Some(interval) = config.patrol_interval {
                    tracing::warn!(
                        interval_secs = interval.as_secs(),
                        "PROOFMESH_RUST_PATROL_INTERVAL_SECS is set but background tasks are \
                         disabled (PROOFMESH_RUST_BACKGROUND_TASKS); result patrol loop not started"
                    );
                }
                #[cfg(unix)]
                if let Some(interval) = config.goldbach_sync_interval {
                    tracing::warn!(
                        interval_secs = interval.as_secs(),
                        "PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS is set but background tasks \
                         are disabled (PROOFMESH_RUST_BACKGROUND_TASKS); goldbach gap discovery \
                         loop not started"
                    );
                }
                (None, BackgroundTasks::empty())
            };
            #[cfg(not(unix))]
            if config.goldbach_sync_interval.is_some() {
                tracing::warn!(
                    "goldbach gap discovery requires a Unix host (the trusted-CLI reader is a \
                     Unix adapter); PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS has no effect \
                     on this platform"
                );
            }

            let policy = HealthPolicyConfig {
                worker_stale_seconds: config.worker_stale_window.as_secs_f64(),
                job_lease_ttl: config.job_lease_ttl.as_secs_f64(),
                ..Default::default()
            };
            let mut verifier_svc =
                VerifierService::new(repositories.clone(), config.backend.clone(), policy);
            if let Some(baseline_policy) = baseline_policy {
                verifier_svc = verifier_svc.with_selfcheck_baseline(&baseline_policy)?;
            }
            let verifier_svc = Arc::new(verifier_svc);
            let oauth = Arc::new(OAuthManager::with_repository(Arc::new(
                PgOAuthRepository::new(pool.clone()),
            )));
            let auth_svc =
                Arc::new(AuthService::new(repositories.clone(), tokens).with_oauth(oauth.clone()));
            let control = Arc::new(HostVerifierService::new(
                auth_svc.clone(),
                verifier_svc,
                host_telemetry,
                queue_wakeup,
            ));
            let metrics: Arc<dyn MetricsService> = control.clone();
            let verifier: Arc<dyn VerifierControlService> = control;

            let operator_settings = Arc::new(AdminSettingsService::new(
                repositories.clone(),
                config.planner_can_create_tasks,
            ));
            let mut mcp_config = mcp_config.with_planner_tools(Arc::new(
                RepositoryPlannerTools::new(repositories.clone(), &config.backend)
                    .with_workbench(registry.workbench.clone()),
            ));
            mcp_config.model_tiers = registry.live.model_tier_catalog();
            let mcp_svc = Arc::new(McpService::new(repositories.clone(), mcp_config));
            let mcp: Arc<dyn McpControlService> = Arc::new(HostMcpService::new(
                auth_svc.clone(),
                mcp_svc,
                operator_settings.clone(),
            ));

            let account = Arc::new(RegistryAccountService::new(
                repositories.clone(),
                config.max_active_leases_per_member.unwrap_or(4),
                reserved_members,
                static_identities,
                registry,
            ));
            // Device flow (#416 E): real GitHub client when the App
            // credentials are configured, otherwise the fail-closed 404 stub
            // (Python: `github` unset → "GitHub login is disabled").
            let mut web: Option<Arc<dyn WebFlow>> = None;
            let device_flow: Arc<dyn DeviceFlowControlService> = match (
                config.github_client_id.as_deref(),
                config.github_client_secret.as_deref(),
            ) {
                (Some(client_id), Some(secret)) if config.github_login => {
                    let client = GitHubDeviceHttpClient::new(client_id)
                        .map_err(|_| "cannot initialize the GitHub device-flow client")?;
                    let client = Arc::new(client);
                    if let Some(origin) = config.github_origin.as_deref() {
                        web = Some(Arc::new(GitHubWebService::new(
                            repositories.clone(),
                            github.unwrap_or_else(|| client.clone()),
                            client_id,
                            secret,
                            origin,
                        )?));
                    }
                    Arc::new(HostDeviceFlowService::new(
                        GitHubDeviceFlowService::new(repositories.clone(), client)
                            .with_account_config(legacy, config.worker_stale_window.as_secs_f64()),
                    ))
                }
                _ => Arc::new(DisabledDeviceFlowService),
            };
            let projects = Arc::new(pm_service::projects::ProjectService::new(
                repositories.clone(),
                operator_settings.clone(),
                config.mcp_lease_ttl,
            ));
            let host_settings: Arc<dyn SettingsControlService> =
                Arc::new(HostSettingsService::new(operator_settings));
            // The Rust Host always wires the certificate queue next to the
            // verifier module, so kproof submissions keep their source once a
            // ready certificate exists (the Python knob for the same fact was
            // `verifier.certificates` being present).
            let gateway = Arc::new(GoldbachGatewayService::new(
                repositories.clone(),
                repositories.clone(),
                true,
            ));
            let planner_svc = Arc::new(
                PlannerWriteService::new(repositories)
                    .with_planner_can_create_tasks(config.planner_can_create_tasks),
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
                device_flow,
                metrics: Some(metrics),
                verifier: Some(verifier),
                mcp: Some(mcp),
                planner: Some(planner),
                settings: Some(host_settings),
                background,
                oauth,
            }
        }
        None if config.allow_unwired => WiredServices {
            projects: None,
            web: None,
            read: Arc::new(UnwiredReadService),
            account: Arc::new(UnwiredAccountControlService),
            device_flow: Arc::new(UnwiredDeviceFlowService),
            metrics: None,
            verifier: None,
            mcp: None,
            planner: None,
            settings: None,
            background: BackgroundTasks::empty(),
            oauth: Arc::new(OAuthManager::new()),
        },
        None => {
            return Err(
                "PROOFMESH_DATABASE_URL is required unless PROOFMESH_RUST_ALLOW_UNWIRED=1".into(),
            );
        }
    };

    let state = AppState::new(wired.read)
        .with_projects(wired.projects)
        .with_github_web(wired.web)
        .with_traffic(config.traffic)
        .with_account_service(wired.account)
        .with_device_flow_service(wired.device_flow)
        .with_trust_proxy_hops(config.trust_proxy_hops)
        .with_metrics_service(wired.metrics)
        .with_verifier_service(wired.verifier)
        .with_mcp_service(wired.mcp)
        .with_planner_service(wired.planner)
        .with_settings_service(wired.settings)
        .with_oauth(wired.oauth)
        .with_telemetry(router_telemetry)
        .with_fallback(fallback)
        .with_routes(config.routes.clone())
        .with_timeout(config.timeout)
        .with_fallback_timeout(config.fallback_timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
            open_registration: config.github_login.then_some(config.open_registration),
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
