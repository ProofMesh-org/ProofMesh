//! Deployment contracts from the original Python topology and template suites.
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}
fn template(name: &str) -> String {
    fs::read_to_string(root().join("deploy").join(name)).unwrap()
}
fn bind() -> String {
    template("pm-host.env.example")
        .lines()
        .find_map(|l| l.trim().strip_prefix("PROOFMESH_RUST_BIND="))
        .unwrap()
        .trim()
        .into()
}
fn proxies(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            (parts.next() == Some("reverse_proxy")).then(|| parts.next().unwrap())
        })
        .collect()
}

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
fn service_inherits_host_environment() {
    let unit = template("pm-host.service.example");
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/pm-host.env"));
    assert!(!unit.contains("Environment=PROOFMESH_RUST_BIND"));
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
                "health",
                "runtime",
                "live",
                "tiers",
                "notices",
                "tasks",
                "metrics",
                "verifiers",
                "mcp",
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

fn dials(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if value["handler"] == "reverse_proxy" {
                for upstream in value["upstreams"].as_array().unwrap() {
                    out.push(upstream["dial"].as_str().unwrap().to_string());
                }
            }
            for item in map.values() {
                dials(item, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                dials(item, out);
            }
        }
        _ => {}
    }
}
fn caddy() -> Command {
    let mut cmd = Command::new(env::var_os("CADDY_BIN").unwrap_or_else(|| "caddy".into()));
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("PROOFMESH_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("PROOFMESH_DOMAIN", "example.test");
    cmd
}
fn adapt(engine: Option<&str>) -> Vec<String> {
    let mut cmd = caddy();
    if let Some(address) = engine {
        cmd.env("PROOFMESH_ENGINE_UPSTREAM", address);
    }
    let output = cmd
        .args(["adapt", "--adapter", "caddyfile", "--config"])
        .arg(root().join("deploy/Caddyfile.example"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut targets = vec![];
    dials(
        &serde_json::from_slice(&output.stdout).unwrap(),
        &mut targets,
    );
    targets
}
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn default_caddy_targets() {
    let targets = adapt(None);
    let expected = bind();
    assert_eq!(targets.iter().filter(|s| **s == expected).count(), 3);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:3000").count(), 2);
}
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn caddy_overrides_only_engine() {
    let targets = adapt(Some("127.0.0.1:9999"));
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:9999").count(), 3);
    assert!(!targets.contains(&bind()));
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:3000").count(), 2);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn public_metrics_denied() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        process::Child,
        time::{Duration, Instant},
    };
    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = Server(
        caddy()
            .args(["run", "--adapter", "caddyfile", "--config"])
            .arg(root().join("deploy/Caddyfile.example"))
            .env("PROOFMESH_DOMAIN", format!("http://{addr}"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env(
                "CADDY_ADMIN",
                format!("unix/{}/admin.sock", dir.path().display()),
            )
            .env(
                "PROOFMESH_ENGINE_UPSTREAM",
                format!("unix/{}/engine.sock", dir.path().display()),
            )
            .env(
                "PROOFMESH_WEB_UPSTREAM",
                format!("unix/{}/web.sock", dir.path().display()),
            )
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    let mut socket = loop {
        if let Ok(conn) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
            break conn;
        }
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "Caddy exited before serving requests"
        );
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "Caddy startup timeout"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        socket,
        "GET /metrics HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    BufReader::new(socket).read_line(&mut response).unwrap();
    assert!(
        matches!(response.split_whitespace().nth(1), Some("403" | "404")),
        "{response}"
    );
}
