use super::*;
use pm_service::verifier::reconciler::{MergeSweep, MERGE_POLL_MIN_INTERVAL};

// Allow two early checks after enqueue and one after a write, across the
// round-robin cursor. Keep the normal five-second tick for slower jobs.
async fn next_merge_tick(
    timer: &mut tokio::time::Interval,
    last: MergeSweep,
    previous: MergeSweep,
) {
    match last {
        MergeSweep::Enqueued | MergeSweep::Applied => timer.reset(),
        MergeSweep::Pending if previous == MergeSweep::Enqueued => {}
        MergeSweep::Idle | MergeSweep::Pending => {
            timer.tick().await;
            return;
        }
    }
    tokio::time::sleep(MERGE_POLL_MIN_INTERVAL).await;
}

fn spawn_points_outbox(
    writers: &BackgroundWriters,
    points: Arc<pm_service::points::PointsRuntime>,
    mut stop: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    writers.spawn(stop.clone(), async move {
        let min_delay = Duration::from_millis(250);
        let max_delay = Duration::from_secs(2);
        let mut delay = min_delay;
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep(delay) => {}
            }
            if *stop.borrow() {
                break;
            }
            match points.flush_claims().await {
                Ok(processed) if processed > 0 => {
                    delay = min_delay;
                }
                Ok(_) => {
                    delay = delay.saturating_mul(2).min(max_delay);
                }
                Err(error) => {
                    let redacted = pm_domain::redact_checkpoint_text(&error.to_string());
                    tracing::warn!(error = %redacted, "points settlement outbox sweep failed");
                    delay = max_delay;
                }
            }
        }
    })
}

/// Builds the full service graph, router, and optional Phase 2 background tasks
/// (single-active `LeaseReclaimer` and opt-in loops).
pub async fn build_host_runtime(config: &HostConfig) -> Result<HostRuntime, String> {
    build_with_github(config, None).await
}

async fn build_with_github(
    config: &HostConfig,
    github: Option<Arc<dyn GitHubWebApi>>,
) -> Result<HostRuntime, String> {
    let router_telemetry = Arc::new(RouterTelemetry::new());

    let wired = match &config.database_url {
        Some(dsn) => {
            let mcp_config = load_mcp_config(config)?;
            let mut pg_pool_config = pool_config(config, dsn);
            pg_pool_config.read_max_connections = config.pg_read_max_connections;
            let pool = if config.pg_schema.is_some() {
                PgPoolHandle::connect_isolated(&pg_pool_config).await
            } else {
                PgPoolHandle::connect(&pg_pool_config).await
            }
            .map_err(|error| format!("failed to connect to PostgreSQL: {error}"))?;
            let channel = queue_channel_for_schema(config.pg_schema.as_deref());
            let repositories = PgRepositories::new(pool.clone())
                .with_notify_channel(channel)
                .with_lease_reclaim_cooldown(config.lease_reclaim_cooldown_secs)
                .with_pmev_inflight_limits(
                    config.pmev_max_member_large_inflight,
                    config.pmev_max_global_dag_inflight,
                );
            let repositories = if config.points_service_url.is_some() {
                repositories.with_points_startup_mode(config.scoring_mode.as_str())
            } else {
                repositories
            };
            verify_startup_schema_migrations(repositories.clone()).await?;
            let points_client = match (&config.points_service_url, &config.points_service_token) {
                (Some(url), Some(token)) => Some(pm_service::points::PointsServiceClient::new(
                    url,
                    token.clone(),
                )?),
                (None, None) => None,
                _ => return Err("points service URL and token must be configured together".into()),
            };
            let points = Arc::new(
                pm_service::points::PointsRuntime::new(
                    Arc::new(repositories.clone()),
                    config.scoring_mode,
                    points_client,
                )
                .with_pmev_token(config.pmev_settlement_token.clone()),
            );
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
            let file = config
                .tier_overrides_file
                .as_ref()
                .map(|path| tier_file::load(path, &TierConfig::default()))
                .transpose()?
                .unwrap_or_default();
            let tiers = TierConfig::new(
                repositories
                    .init_model_tiers_with_file(
                        &config.tier_overrides,
                        &config.member_tier_overrides,
                        &file.tier_overrides,
                        &file.member_tier_overrides,
                    )
                    .await
                    .map_err(|e| format!("failed to initialize model tiers: {e}"))?,
            );
            let override_members: BTreeSet<String> =
                tiers.member_tier_overrides.keys().cloned().collect();
            let mut registry =
                ServiceRegistry::new(repositories.clone(), system, tokens.clone(), tiers)
                    .with_presence_tracker(presence_tracker.clone());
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
            if let Some(primary) = config
                .external_verifier
                .as_ref()
                .and_then(|ext| ext.trusted.as_ref())
            {
                for (id, aliases) in &config.verifier_stats_pools {
                    registry.live = registry.live.with_pmev_pool_stats(
                        aliases,
                        format!("{}/pools/{id}", primary.url),
                        primary.submit_token.clone(),
                    );
                }
            }
            let verifier_pool_client = registry.live.verifier_pool_client();
            let live_import_evidence: Option<Arc<dyn pm_service::workbench::ImportEvidence>> =
                verifier_pool_client.as_ref().map(|pool| {
                    Arc::new(pool.import_evidence())
                        as Arc<dyn pm_service::workbench::ImportEvidence>
                });
            if let Some(evidence) = live_import_evidence.clone() {
                registry = registry.with_import_evidence(evidence);
            }
            let registry = Arc::new(registry);
            let operator_settings = Arc::new(AdminSettingsService::new(
                repositories.clone(),
                config.planner_can_create_tasks,
            ));
            let member_overrides = Arc::new(MemberOverrideIndex::new(
                registry.live.tier_snapshot().digest.clone(),
                override_members,
            ));
            let read = RegistryService::new(
                registry.clone(),
                config.public_live_cache,
                HealthExtras {
                    l1_sandbox: config.l1_sandbox.clone(),
                    unsafe_host_l1: config.unsafe_host_l1,
                    metacognition: config.metacognition,
                },
            )
            .with_member_overrides(member_overrides)
            .with_private_live_cache_ttl(config.private_live_cache);
            let admin_live_cache = Arc::new(AdminLiveCache::new(config.private_live_cache));
            let catalog = Arc::new(CatalogWriter::new(
                repositories.clone(),
                &read,
                admin_live_cache.clone(),
            ));
            let tier_reload = config.tier_overrides_file.clone().map(|path| {
                Arc::new(ModelTierReload {
                    catalog: catalog.clone(),
                    path,
                })
            });
            let host_settings: Arc<dyn SettingsControlService> =
                Arc::new(HostSettingsService::new(operator_settings.clone(), catalog));
            let read = Arc::new(read.with_settings(host_settings.clone()));

            let mut host_telemetry =
                HostTelemetry::new(router_telemetry.clone(), Some(pool.clone()));
            if points.configured() {
                host_telemetry = host_telemetry.with_points_outbox(points.outbox_metrics().clone());
            }
            let host_telemetry = Arc::new(host_telemetry);
            let import_metrics = host_telemetry.lean_imports.clone();
            let verifier_bridge = match config.external_verifier.clone() {
                Some(ext_cfg) => {
                    let interval = ext_cfg.reconcile_interval;
                    let client = pm_service::verifier::HttpExternalVerifier::new(ext_cfg)?
                        .with_router_terminal_token(
                            config.verifier_router_terminal_token.clone(),
                        )?;
                    let bridge = Arc::new(
                        pm_service::verifier::ExternalVerifierBridge::new(
                            repositories.clone(),
                            Arc::new(client),
                        )
                        .with_pmev_admission(config.pmev_admission)
                        .with_formal_compute(
                            config.formal_compute.as_ref(),
                            config
                                .external_verifier
                                .as_ref()
                                .and_then(|ext| ext.trusted.as_ref()),
                        )?
                        .with_import_metrics(import_metrics.clone())
                        .with_points(Some(points.clone())),
                    );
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
                .with_import_metrics(import_metrics.clone())
                .for_delivery_project(project.clone());
                let wake = Arc::new(tokio::sync::Notify::new());
                project_wakes
                    .entry(project.clone())
                    .or_default()
                    .push(wake.clone());
                delivery_bridges.push((Arc::new(bridge), ext.reconcile_interval, wake));
            }

            let background = if config.background_tasks {
                let writers = BackgroundWriters::open(config.background_lock_file.as_deref())?;
                let (shutdown_tx, shutdown_rx) = watch::channel(false);
                let mut handles = Vec::new();
                let reclaimer_handle = spawn_reclaimer_loop(
                    &writers,
                    repositories.clone(),
                    config.reclaim_interval,
                    host_telemetry.clone(),
                    shutdown_rx.clone(),
                );
                handles.push(reclaimer_handle);
                if points.configured() {
                    handles.push(spawn_points_outbox(
                        &writers,
                        points.clone(),
                        shutdown_rx.clone(),
                    ));
                }
                if let Some((ref bridge, interval, ref wake)) = verifier_bridge {
                    // Full-file checks must not delay leaf or delivery reconciliation.
                    let merger = bridge.clone();
                    let mut stop = shutdown_rx.clone();
                    handles.push(writers.spawn(shutdown_rx.clone(), async move {
                        let mut cursor = String::new();
                        let mut timer = tokio::time::interval(Duration::from_secs(5));
                        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        let mut last = MergeSweep::Idle;
                        let mut previous = MergeSweep::Idle;
                        loop {
                            tokio::select! {
                                _ = stop.changed() => break,
                                _ = next_merge_tick(&mut timer, last, previous) => {}
                            }
                            previous = last;
                            last = merger.reconcile_merge(&mut cursor).await.unwrap_or_else(|error| {
                                tracing::warn!(%error,"full-file verifier reconciliation failed");
                                MergeSweep::Idle
                            });
                        }
                    }));
                    handles.push(spawn_verifier_reconciler_loop(
                        &writers,
                        bridge.clone(),
                        interval,
                        wake.clone(),
                        shutdown_rx.clone(),
                    ));
                }
                for (bridge, interval, wake) in delivery_bridges {
                    handles.push(spawn_verifier_reconciler_loop(
                        &writers,
                        bridge,
                        interval,
                        wake,
                        shutdown_rx.clone(),
                    ));
                }
                // This is a read-only refresh of each process's local cache.
                // Keep the standby ready even while the other slot writes.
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
                BackgroundTasks::new(shutdown_tx, handles)
            } else {
                if verifier_bridge.is_some() || !delivery_bridges.is_empty() {
                    tracing::warn!(
                        "external ProofMesh-Verifier is configured but PROOFMESH_RUST_BACKGROUND_TASKS=false; v4 delivery verifications and background MCP reconciliation will not run"
                    );
                }
                if points.configured() {
                    let writers = BackgroundWriters::open(config.background_lock_file.as_deref())?;
                    let (shutdown_tx, shutdown_rx) = watch::channel(false);
                    let writer = spawn_points_outbox(&writers, points.clone(), shutdown_rx);
                    BackgroundTasks::new(shutdown_tx, vec![writer])
                } else {
                    BackgroundTasks::empty()
                }
            };

            let metrics_svc = MetricsExportService::new();
            let auth_svc = Arc::new(AuthService::new(repositories.clone(), tokens));
            let metrics: Arc<dyn MetricsService> =
                Arc::new(HostMetricsService::new(metrics_svc, host_telemetry));

            let mut planner_tools =
                RepositoryPlannerTools::new(repositories.clone(), &config.backend)
                    .with_planner_startup(config.planner_can_create_tasks)
                    .with_admission_policy(config.task_admission)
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
            let mcp: Arc<dyn McpControlService> = Arc::new(
                HostMcpService::new(auth_svc.clone(), mcp_svc, operator_settings.clone())
                    .with_points(points.clone()),
            );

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
            let account = Arc::new(
                RegistryAccountService::new(
                    repositories.clone(),
                    config.max_active_leases_per_member.unwrap_or(4),
                    static_identities,
                    registry,
                    AdminOverviewDeps {
                        summary: AdminOverviewSummary::from_config(config),
                        operator_settings: operator_settings.clone(),
                        github: GitHubAccountService::new(repositories.clone()),
                        admin_live_cache,
                    },
                    read.public_live_cache.clone(),
                    read.leaderboard_cache.clone(),
                    read.live_coalescer.clone(),
                    tier_reload,
                )
                .with_points(points.clone()),
            );
            let runner_routes = pm_service::verifier::lanes::runner::RunnerRoutes::from_config(
                config.background_tasks,
                config.external_verifier.as_ref(),
                &config.delivery_verifiers,
            );
            let mut projects_svc = pm_service::projects::ProjectService::new(
                repositories.clone().with_runner_preflight(runner_routes),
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
                projects_svc =
                    projects_svc.with_on_delivery_submitted(Arc::new(move |project_id: &str| {
                        if let Some(wakes) = project_wakes.get(project_id) {
                            for wake in wakes {
                                wake.notify_one();
                            }
                        }
                        if let Some(wake) = &default_wake {
                            wake.notify_one();
                        }
                    }));
            }
            // Profiles and tickets require github_members. Keep both routes and
            // discovery disabled on static-token sites, even with PostgreSQL.
            let planner_flow = web.as_ref().map(|_| {
                Arc::new(pm_service::planner_flow::PlannerFlow::new(Arc::new(
                    repositories.clone(),
                )))
            });
            let multi_merge = config.multi_merge.clone().map(|cfg| {
                pm_service::verifier::MultiMergeService::new(Arc::new(repositories.clone()), cfg)
                    .with_import_metrics(import_metrics)
            });
            let formal_compute = config.formal_compute.clone().map(|cfg| {
                Arc::new(pm_service::formal_compute::FormalComputeService::new(
                    Arc::new(repositories.clone()),
                    cfg,
                )) as Arc<dyn pm_service::formal_compute::FormalComputeApi>
            });
            let projects = Arc::new(projects_svc);
            let olean = Arc::new(pm_service::olean::OleanService::github(
                Arc::new(repositories.clone()),
                config.olean_cache_token.clone(),
                config.olean_grants_per_hour,
            )?);
            let profiles = Arc::new(pm_service::profiles::ProfileService::new(Arc::new(
                repositories.clone(),
            )));
            let planner_svc = Arc::new(
                PlannerWriteService::new(repositories)
                    .with_admission_policy(config.task_admission)
                    .with_planner_can_create_tasks(config.planner_can_create_tasks)
                    .with_external_verifier_opt(external_verifier_runtime),
            );
            let planner: Arc<dyn PlannerControlService> = Arc::new(HostPlannerService::new(
                auth_svc,
                planner_svc,
                config.backend.clone(),
            ));

            WiredServices {
                profiles: Some(profiles),
                points: Some(points),
                olean: Some(olean),
                projects: Some(projects),
                web,
                read,
                account,
                metrics: Some(metrics),
                mcp: Some(mcp),
                planner: Some(planner),
                planner_flow,
                settings: Some(host_settings),
                multi_merge,
                formal_compute,
                background,
            }
        }
        None if config.allow_unwired => WiredServices {
            profiles: None,
            points: None,
            olean: None,
            projects: None,
            web: None,
            read: Arc::new(UnwiredReadService),
            account: Arc::new(UnwiredAccountControlService),
            metrics: None,
            mcp: None,
            planner: None,
            planner_flow: None,
            settings: None,
            multi_merge: None,
            formal_compute: None,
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
        .with_olean(wired.olean)
        .with_projects(wired.projects)
        .with_profiles(wired.profiles)
        .with_github_web(wired.web)
        .with_traffic(config.traffic)
        .with_account_service(wired.account)
        .with_trust_proxy_hops(config.trust_proxy_hops)
        .with_metrics_service(wired.metrics)
        .with_mcp_service(wired.mcp)
        .with_planner_service(wired.planner)
        .with_planner_flow(wired.planner_flow)
        .with_settings_service(wired.settings)
        .with_points(wired.points)
        .with_verifier_quarantine_token(config.verifier_quarantine_token.clone())
        .with_formal_compute(wired.formal_compute)
        .with_multi_merge(wired.multi_merge)
        .with_telemetry(router_telemetry)
        .with_routes(config.routes.clone())
        .with_timeout(config.timeout)
        .with_runtime_flags(RuntimeFlags {
            metacognition: config.metacognition,
            client_artifacts_hosted: config.client_artifacts_hosted,
            open_registration: config.github_login.then_some(config.open_registration),
            installer_origin,
            installer_channel: config.installer_channel.clone(),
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
    build_host_runtime(config)
        .await
        .map(|runtime| runtime.router)
}

#[cfg(test)]
pub async fn build_host_router_with_github(
    config: &HostConfig,
    github: Arc<dyn GitHubWebApi>,
) -> Result<Router, String> {
    build_with_github(config, Some(github))
        .await
        .map(|runtime| runtime.router)
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn merge_checks_are_bounded_and_keep_the_normal_tick() {
    use MergeSweep::*;
    let mut timer = tokio::time::interval(Duration::from_secs(5));
    let mut previous = Idle;
    let start = tokio::time::Instant::now();
    for (last, second) in [
        (Idle, 0),
        (Idle, 5),
        (Enqueued, 6),
        (Pending, 7),
        (Pending, 10),
        (Pending, 15),
        (Applied, 16),
        (Idle, 20),
        (Enqueued, 21),
        (Idle, 25),
    ] {
        next_merge_tick(&mut timer, last, previous).await;
        assert_eq!(start.elapsed().as_secs(), second);
        previous = last;
    }
}
