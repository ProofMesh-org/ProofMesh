#[test]
fn engine_listener_matches_all_engine_routes() {
    let caddy = template("Caddyfile.example");
    let targets: Vec<_> = proxies(&caddy)
        .into_iter()
        .filter_map(|s| {
            s.strip_prefix("{$PROOFMESH_ENGINE_UPSTREAM:")?
                .strip_suffix('}')
        })
        .collect();
    assert!(targets.len() >= 3);
    let expected = bind();
    assert!(targets.iter().all(|&s| s == expected));
}
#[test]
fn no_literal_proxy_addresses() {
    assert!(proxies(&template("Caddyfile.example"))
        .iter()
        .all(|s| s.starts_with("{$")));
}
#[test]
fn separate_web_service() {
    assert!(proxies(&template("Caddyfile.example"))
        .contains(&"{$PROOFMESH_WEB_UPSTREAM:127.0.0.1:3000}"));
}
#[test]
fn separate_draft_service() {
    assert!(proxies(&template("Caddyfile.example"))
        .contains(&"{$PROOFMESH_DRAFT_UPSTREAM:127.0.0.1:8792}"));
}
#[test]
fn caddy_template_worker_account_and_client_contracts() {
    let caddy = template("Caddyfile.example");
    let worker_routes = [
        "/v1/capacity",
        "/v1/resource-claim",
        "/v1/dispatch-ack",
        "/v1/start",
        "/v1/decline",
        "/v1/claim",
        "/v1/payload",
        "/v1/runner-payload",
        "/v1/renew",
        "/v1/complete",
        "/v1/enroll",
        "/v1/draft/enroll",
        "/v1/draft/plan",
    ];
    let expected_path_line = format!("path {}", worker_routes.join(" "));
    assert_eq!(
        caddy
            .lines()
            .filter(|line| line.trim() == expected_path_line)
            .count(),
        2,
        "expected identical 12-route path allowlist in @workerPost and @workerNotPost"
    );
    assert!(caddy.contains("max_size 65536"));
    assert!(!caddy.contains("max_size 32768"));
    assert!(caddy.contains("header Accept *text/html*"));
    assert!(caddy.contains("header Cache-Control \"no-store\""));
    assert_eq!(
        caddy
            .lines()
            .filter(|line| line.trim() == "header +Vary \"Accept\"")
            .count(),
        2
    );
    let client_line = caddy
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("@client path "))
        .expect("missing @client matcher");
    assert_eq!(client_line, "@client path /install.sh /install.ps1");
    for retired in [
        "/client.pyz",
        "/client.pyz.sha256",
        "/client-bundle.json",
        "/.well-known/",
        "/api/verifiers/heartbeat",
    ] {
        assert!(
            !caddy
                .lines()
                .filter(|line| !line.trim_start().starts_with('#'))
                .any(|line| line.contains(retired)),
            "retired Host proxy path still active in Caddyfile.example: {retired}"
        );
    }
}
// Check the effective executable in the service template, not mentions of
// language names or comments. An empty ExecStart resets prior entries.
fn service_exec_start_programs(unit: &str) -> Vec<&str> {
    let mut service = false;
    let mut programs = Vec::new();
    for line in unit.lines().map(str::trim) {
        if line.starts_with('[') {
            service = line == "[Service]";
            continue;
        }
        if !service || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "ExecStart" {
            continue;
        }
        if let Some(program) = value.split_whitespace().next() {
            programs.push(program.trim_matches(['"', '\'']));
        } else {
            programs.clear();
        }
    }
    programs
}

#[test]
fn service_inherits_host_environment() {
    let unit = template("pm-host.service.example");
    assert_eq!(
        service_exec_start_programs(&unit),
        ["/opt/proofmesh/bin/pm-host"]
    );
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/pm-host.env"));
    assert!(!unit.contains("Environment=PROOFMESH_RUST_BIND"));
}

#[test]
fn optional_archive_drop_in_only_opens_the_current_slot() {
    let unit = template("production/pm-host@.service");
    assert!(unit
        .lines()
        .any(|line| line.trim() == "ProtectSystem=strict"));
    assert!(!unit.contains("PROOFMESH_ARCHIVE_DIR="));
    let drop_in = template("production/pm-host-archive.conf.example");
    let directives = drop_in
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect::<Vec<_>>();
    assert_eq!(
        directives,
        [
            "[Service]",
            "Environment=PROOFMESH_ARCHIVE_DIR=/var/lib/proofmesh/host-archive/%i",
            "ReadWritePaths=/var/lib/proofmesh/host-archive/%i",
        ]
    );
}

#[test]
fn host_units_budget_for_recovery_and_limit_restart_bursts() {
    for path in ["pm-host.service.example", "production/pm-host@.service"] {
        let unit = template(path);
        let mut section = "";
        let mut policy = Vec::new();
        for line in unit.lines().map(str::trim) {
            if line.starts_with('[') {
                section = line;
            } else if matches!(
                line.split_once('=').map(|(key, _)| key.trim()),
                Some(
                    "Restart"
                        | "RestartSec"
                        | "RestartSteps"
                        | "RestartMaxDelaySec"
                        | "StartLimitIntervalSec"
                        | "StartLimitBurst"
                )
            ) {
                policy.push((section, line));
            }
        }
        policy.sort_unstable();
        assert_eq!(
            policy,
            [
                ("[Service]", "Restart=on-failure"),
                ("[Service]", "RestartMaxDelaySec=2s"),
                ("[Service]", "RestartSec=500ms"),
                ("[Service]", "RestartSteps=2"),
                ("[Unit]", "StartLimitBurst=8"),
                ("[Unit]", "StartLimitIntervalSec=20s"),
            ],
            "check the effective restart and admission policies for {path}",
        );
    }
}
#[test]
fn blue_green_production_templates_match_slot_contract() {
    let unit = template("production/pm-host@.service");
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/server.env"));
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/pm-host.env"));
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/pm-host-%i.env"));
    assert!(unit.contains("EnvironmentFile=-/opt/proofmesh/production/host-%i/host.env"));
    assert_eq!(
        service_exec_start_programs(&unit),
        ["/opt/proofmesh/production/host-%i/bin/pm-host"]
    );
    assert!(unit.contains("KillMode=mixed"));
    assert!(unit.contains("TimeoutStopSec=45"));
    assert!(!unit.contains("Environment=PROOFMESH_RUST_BIND"));

    let upstream = template("production/host-upstream.caddy");
    assert_eq!(proxies(&upstream), vec!["127.0.0.1:8788"]);
}
#[test]
fn forwarded_groups_present() {
    let env = template("pm-host.env.example");
    assert!(
        !env.lines()
            .any(|l| l.trim().starts_with("PROOFMESH_RUST_ROUTES=")),
        "deploy/pm-host.env.example should configure PROOFMESH_CAPABILITIES instead of legacy PROOFMESH_RUST_ROUTES"
    );
    let mut routes: Vec<&str> = Vec::new();
    for token in env
        .lines()
        .filter_map(|s| s.trim().strip_prefix("PROOFMESH_CAPABILITIES="))
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match token {
            "core" => routes.extend([
                "health", "runtime", "live", "tiers", "notices", "tasks", "metrics", "mcp",
                "planner",
            ]),
            "core-read" => {
                routes.extend(["health", "runtime", "live", "tiers", "notices", "tasks"])
            }
            other => routes.push(other),
        }
    }
    for group in [
        "health", "runtime", "live", "tiers", "notices", "tasks", "mcp",
    ] {
        assert!(routes.contains(&group), "missing route group {group}");
    }
    for opt_in in [
        "admin-control",
        "invites",
        "agents",
        "github-device",
        "projects",
        "patrol",
        "goldbach-ops",
    ] {
        assert!(
            !routes.contains(&opt_in),
            "default template must not auto-enable opt-in capability {opt_in}"
        );
    }
}
#[test]
fn fallback_is_opt_in() {
    assert!(!template("pm-host.env.example")
        .lines()
        .any(|l| l.trim().starts_with("PROOFMESH_FALLBACK_UPSTREAM=")));
}
#[test]
fn readme_documents_local_and_deployment_addresses() {
    let readme = fs::read_to_string(root().join("README.md")).unwrap();
    for value in [
        "127.0.0.1:8787",
        "deploy/pm-host.env.example",
        bind().rsplit(':').next().unwrap(),
    ] {
        assert!(readme.contains(value), "missing {value}");
    }
}
#[test]
fn templates_are_sqlite_free() {
    let mut found = false;
    for entry in fs::read_dir(root().join("deploy")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "example") {
            found = true;
            for (n, line) in fs::read_to_string(&path).unwrap().lines().enumerate() {
                assert!(
                    !line.to_ascii_lowercase().contains("sqlite"),
                    "{}:{}",
                    path.display(),
                    n + 1
                );
            }
        }
    }
    assert!(found);
}
