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
#[test]
fn service_inherits_host_environment() {
    let unit = template("pm-host.service.example");
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/pm-host.env"));
    assert!(!unit.contains("Environment=PROOFMESH_RUST_BIND"));
}
#[test]
fn blue_green_production_templates_match_slot_contract() {
    let unit = template("production/pm-host@.service");
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/server.env"));
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/pm-host.env"));
    assert!(unit.contains("EnvironmentFile=/etc/proofmesh/pm-host-%i.env"));
    assert!(unit.contains("EnvironmentFile=-/opt/proofmesh/production/host-%i/host.env"));
    assert!(unit.contains("ExecStart=/opt/proofmesh/production/host-%i/bin/pm-host"));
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
fn adapt_with(overrides: &[(&str, &str)]) -> Vec<String> {
    let mut cmd = caddy();
    for (key, value) in overrides {
        cmd.env(key, value);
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
    let targets = adapt_with(&[]);
    let expected = bind();
    assert_eq!(targets.iter().filter(|s| **s == expected).count(), 3);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:3000").count(), 2);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:8792").count(), 1);
}
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn caddy_overrides_only_engine() {
    let targets = adapt_with(&[("PROOFMESH_ENGINE_UPSTREAM", "127.0.0.1:9999")]);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:9999").count(), 3);
    assert!(!targets.contains(&bind()));
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:3000").count(), 2);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:8792").count(), 1);
}
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn caddy_overrides_only_draft() {
    let targets = adapt_with(&[("PROOFMESH_DRAFT_UPSTREAM", "127.0.0.1:9998")]);
    let expected = bind();
    assert_eq!(targets.iter().filter(|s| **s == expected).count(), 3);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:3000").count(), 2);
    assert_eq!(targets.iter().filter(|s| *s == "127.0.0.1:9998").count(), 1);
    assert!(!targets.iter().any(|s| s == "127.0.0.1:8792"));
}

#[cfg(target_os = "linux")]
struct CaddyServer(std::process::Child);

#[cfg(target_os = "linux")]
#[path = "deployment/mcp_traffic.rs"]
mod mcp_traffic;

#[cfg(target_os = "linux")]
impl Drop for CaddyServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn production_web_assets_survive_one_cutover() {
    use std::{
        os::unix::{fs::symlink, net::UnixStream},
        time::{Duration, Instant},
    };

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let socket = base.join("http.sock");
    for release in ["a", "b", "c"] {
        fs::create_dir_all(base.join(release).join("assets")).unwrap();
        fs::write(base.join(release).join("index.html"), release).unwrap();
    }
    const JS: &str = "text/javascript";
    let assets = [
        (
            "a",
            "Workbench-A_b-cd12.js",
            JS,
            "import('./Tree-aabbccdd.js')",
        ),
        ("a", "Tree-aabbccdd.js", JS, "export default 'a'"),
        (
            "a",
            "Workbench-aaaabbbb.css",
            "text/css",
            ".tree{color:red}",
        ),
        ("a", "Math-Bold-abcdefgh.woff2", "font/woff2", "font"),
        ("b", "Shared-12345678.js", JS, "export default 'current'"),
        ("b", "Workbench-bbbbbbbb.js", JS, "export default 'b'"),
        ("b", "plain.css", "text/css", "body{}"),
    ];
    for (release, file, _, content) in assets {
        fs::write(base.join(release).join("assets").join(file), content).unwrap();
    }
    fs::write(base.join("a/assets/Shared-12345678.js"), "old").unwrap();
    let previous_only = ["plain.js", "page-12345678.html", "script-12345678.js.map"];
    for name in previous_only {
        fs::write(base.join("a/assets").join(name), "old").unwrap();
    }
    let switch = |name: &str, release: &str| {
        symlink(base.join(release), base.join("next")).unwrap();
        fs::rename(base.join("next"), base.join(name)).unwrap();
    };
    switch("web", "a");
    fs::write(
        base.join("web-assets.caddy"),
        template("production/web-assets.caddy"),
    )
    .unwrap();
    let config = base.join("Caddyfile");
    fs::write(
        &config,
        r#"{
    admin off
}
http://:8080 {
    bind unix/{$PROOFMESH_PRODUCTION_ROOT}/http.sock
    route {
        import web-assets.caddy
        handle {
            root * {$PROOFMESH_PRODUCTION_ROOT}/web
            try_files {path} /index.html
            file_server
        }
    }
}
"#,
    )
    .unwrap();
    let mut server = CaddyServer(
        caddy()
            .args(["run", "--adapter", "caddyfile", "--config"])
            .arg(config)
            .env("PROOFMESH_PRODUCTION_ROOT", base)
            .env("XDG_CONFIG_HOME", base.join("config"))
            .env("XDG_DATA_HOME", base.join("data"))
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while UnixStream::connect(&socket).is_err() {
        assert!(server.0.try_wait().unwrap().is_none(), "Caddy exited");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "Caddy startup timeout"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .unix_socket(socket)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let get = |path: &str| {
        client
            .get(format!("http://localhost{path}"))
            .send()
            .unwrap()
    };
    let check = |path: &str, mime: &str, body: &str| {
        let response = get(path);
        assert_eq!(response.status(), 200, "{path}");
        let content_type = response.headers()["content-type"].to_str().unwrap();
        let actual = content_type.split(';').next().unwrap();
        assert!(
            actual == mime || (mime == JS && actual == "application/javascript"),
            "{path}: {actual}"
        );
        assert_eq!(response.bytes().unwrap(), body, "{path}");
    };

    // Load the old page, but request its lazy modules only after switching.
    check("/", "text/html", "a");
    switch("web-previous", "a");
    switch("web", "b");
    check("/workbench", "text/html", "b");
    for (_, name, mime, content) in assets {
        check(&format!("/assets/{name}"), mime, content);
    }
    for name in previous_only.into_iter().chain(["Unknown-12345678.js"]) {
        let path = format!("/assets/{name}");
        let response = get(&path);
        assert_eq!(response.status(), 404, "{path}");
        assert_eq!(response.headers()["cache-control"], "no-store", "{path}");
    }
    switch("web-previous", "b");
    switch("web", "c");
    assert_eq!(get("/assets/Workbench-A_b-cd12.js").status(), 404);
    check("/assets/Workbench-bbbbbbbb.js", JS, "export default 'b'");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn public_metrics_denied() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        time::{Duration, Instant},
    };
    let dir = tempfile::tempdir().unwrap();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = CaddyServer(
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

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn draft_routes_and_internal_isolation() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };
    struct MockUpstream {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for MockUpstream {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
    fn spawn_mock(label: &'static str) -> MockUpstream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = conn else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();
                let mut auth = String::new();
                let mut host = String::new();
                let mut content_len: usize = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        let k = k.trim().to_ascii_lowercase();
                        let v = v.trim();
                        match k.as_str() {
                            "authorization" => auth = v.to_owned(),
                            "host" => host = v.to_owned(),
                            "content-length" => content_len = v.parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                }
                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 && reader.read_exact(&mut body_buf).is_err() {
                    continue;
                }
                let body = format!("{label}:{method}:{path}:{auth}:{host}:{}", body_buf.len());
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        MockUpstream {
            addr,
            stop,
            handle: Some(handle),
        }
    }
    fn send(addr: SocketAddr, req: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        if let Err(err) = stream.write_all(req.as_bytes()) {
            assert!(
                matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ),
                "unexpected write error: {err}"
            );
        }
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
                Err(err)
                    if err.kind() == std::io::ErrorKind::ConnectionReset && !bytes.is_empty() =>
                {
                    break;
                }
                Err(err) => panic!("unexpected read error: {err}"),
            }
        }
        let raw = String::from_utf8_lossy(&bytes);
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, head.to_owned(), body.to_owned())
    }

    let draft_mock = spawn_mock("draft");
    let web_mock = spawn_mock("web");
    let dir = tempfile::tempdir().unwrap();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = CaddyServer(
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
            .env("PROOFMESH_WEB_UPSTREAM", web_mock.addr.to_string())
            .env("PROOFMESH_DRAFT_UPSTREAM", draft_mock.addr.to_string())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
            break;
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
    }

    // 1. /internal and /internal/* must return 404 publicly (never leak to Web SPA or draft server).
    for (method, path) in [
        ("GET", "/internal"),
        ("GET", "/internal/drafts/test"),
        ("POST", "/internal/drafts"),
    ] {
        let req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        let (status, head, body) = send(addr, &req);
        assert_eq!(status, 404, "{method} {path}: {head}\n{body}");
    }

    // 2. All 12 unified worker routes proxy POST with Authorization and Host intact.
    for path in [
        "/v1/capacity",
        "/v1/resource-claim",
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
    ] {
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer pmt_test_token\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        let (status, head, body) = send(addr, &req);
        assert_eq!(status, 200, "POST {path}: {head}\n{body}");
        assert_eq!(
            body,
            format!("draft:POST:{path}:Bearer pmt_test_token:{addr}:2")
        );
    }

    // 3. Non-POST methods on worker routes are denied with 405 and Allow: POST.
    for (method, path) in [
        ("GET", "/v1/capacity"),
        ("GET", "/v1/resource-claim"),
        ("PUT", "/v1/start"),
        ("DELETE", "/v1/decline"),
        ("GET", "/v1/runner-payload"),
        ("GET", "/v1/enroll"),
        ("GET", "/v1/draft/enroll"),
        ("HEAD", "/v1/draft/plan"),
        ("PUT", "/v1/claim"),
        ("DELETE", "/v1/complete"),
    ] {
        let req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        let (status, head, _) = send(addr, &req);
        assert_eq!(status, 405, "{method} {path}: {head}");
        assert!(
            head.lines().any(|l| l.eq_ignore_ascii_case("allow: post")),
            "missing Allow: POST for {method} {path}: {head}"
        );
    }

    // 4. Request body limit on worker routes is 65536 bytes (64 KiB, MAX_BODY_BYTES).
    let ok_payload = "x".repeat(65_536);
    let req_ok = format!(
        "POST /v1/draft/enroll HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_payload}",
        ok_payload.len()
    );
    let (status, head, body) = send(addr, &req_ok);
    assert_eq!(status, 200, "65536B worker body: {head}\n{body}");
    assert_eq!(body, format!("draft:POST:/v1/draft/enroll::{addr}:65536"));

    let too_big = "x".repeat(65_537);
    let req_big = format!(
        "POST /v1/draft/enroll HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{too_big}",
        too_big.len()
    );
    let (status, head, _) = send(addr, &req_big);
    assert_eq!(status, 413, "65537B worker body must fail with 413: {head}");

    // 5. Non-allowlisted /v1/* paths (internal Host queue/stats/admin endpoints) return 404.
    for path in [
        "/v1",
        "/v1/other",
        "/v1/enqueue",
        "/v1/enqueue-lean",
        "/v1/enqueue-runner",
        "/v1/status",
        "/v1/stats",
        "/v1/workers/unquarantine",
        "/v1/capacity/extra",
        "/v1/draft/enroll/extra",
    ] {
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer pmt_test_token\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        let (status, head, body) = send(addr, &req);
        assert_eq!(status, 404, "POST {path}: {head}\n{body}");
        assert!(
            !body.starts_with("draft:") && !body.starts_with("web:"),
            "non-allowlisted {path} leaked to upstream: {body}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn caddy_http2_early_response_with_timeouts_does_not_panic() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        process::{Child, Stdio},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        thread,
        time::{Duration, Instant},
    };
    use wait_timeout::ChildExt;

    struct EarlyResponseBackend {
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Drop for EarlyResponseBackend {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn spawn_early_response_backend() -> EarlyResponseBackend {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                }
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                let (status, reason) = if path == "/health" {
                    ("200", "OK")
                } else {
                    ("401", "Unauthorized")
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        EarlyResponseBackend {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn curl_request(url: &str, protocol: &str) -> (String, std::process::Output) {
        let output = Command::new("curl")
            .args([
                "--silent",
                "--show-error",
                "--insecure",
                "--noproxy",
                "*",
                protocol,
                "--connect-timeout",
                "3",
                "--max-time",
                "10",
                "--output",
                "/dev/null",
                "--write-out",
                "%{http_code}:%{http_version}",
                url,
            ])
            .output()
            .unwrap();
        (String::from_utf8_lossy(&output.stdout).into_owned(), output)
    }

    fn wait_for_health(url: &str, protocol: &str, expected_version: &str) {
        let started = Instant::now();
        loop {
            let (result, output) = curl_request(url, protocol);
            if output.status.success() && result == format!("200:{expected_version}") {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "Caddy did not serve {protocol} health successfully: {result}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_for_child(child: &mut Child) {
        match child.wait_timeout(Duration::from_secs(15)).unwrap() {
            Some(status) => {
                assert!(status.success(), "streaming curl request failed: {status}");
                let mut output = String::new();
                child
                    .stdout
                    .take()
                    .unwrap()
                    .read_to_string(&mut output)
                    .unwrap();
                // Caddy can surface 502 when it cancels the upstream body copy after
                // receiving this early 400/401 response. The process-liveness check
                // below is the regression assertion for the HTTP/2 panic path.
                assert!(
                    matches!(output.as_str(), "400" | "401" | "502"),
                    "early response status was {output:?}"
                );
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("streaming HTTP/2 curl request did not finish");
            }
        }
    }

    let backend = spawn_early_response_backend();
    let dir = tempfile::tempdir().unwrap();
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);
    let certificate = dir.path().join("localhost.crt");
    let private_key = dir.path().join("localhost.key");
    let certificate_status = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost,IP:127.0.0.1",
            "-keyout",
            private_key.to_str().unwrap(),
            "-out",
            certificate.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        certificate_status.status.success(),
        "openssl could not generate the test certificate: {}",
        String::from_utf8_lossy(&certificate_status.stderr)
    );
    let caddyfile = dir.path().join("Caddyfile");
    fs::write(
        &caddyfile,
        format!(
            "{{\n    admin off\n    auto_https off\n    servers :{} {{\n        timeouts {{\n            read_header 10s\n            read_body 3s\n            idle 10s\n        }}\n    }}\n}}\nhttps://localhost:{} {{\n    tls {} {}\n    reverse_proxy {}\n}}\n",
            proxy_addr.port(),
            proxy_addr.port(),
            certificate.display(),
            private_key.display(),
            backend.addr
        ),
    )
    .unwrap();
    let mut caddy_process = caddy()
        .args(["run", "--adapter", "caddyfile", "--config"])
        .arg(&caddyfile)
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let caddy_pid = caddy_process.id();
    let base_url = format!("https://localhost:{}", proxy_addr.port());
    wait_for_health(&format!("{base_url}/health"), "--http2", "2");

    let mut children = Vec::new();
    let mut writers = Vec::new();
    for _ in 0..24 {
        let mut child = Command::new("curl")
            .args([
                "--silent",
                "--show-error",
                "--insecure",
                "--noproxy",
                "*",
                "--http2",
                "--request",
                "POST",
                "--header",
                "Content-Type: application/octet-stream",
                "--data-binary",
                "@-",
                "--max-time",
                "10",
                "--output",
                "/dev/null",
                "--write-out",
                "%{http_code}",
                &format!("{base_url}/early"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writers.push(thread::spawn(move || {
            let chunk = vec![b'x'; 16 * 1024];
            for _ in 0..64 {
                if input.write_all(&chunk).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }));
        children.push(child);
    }
    for child in &mut children {
        wait_for_child(child);
    }
    for writer in writers {
        writer.join().unwrap();
    }

    assert!(
        caddy_process.try_wait().unwrap().is_none(),
        "Caddy exited after concurrent early HTTP/2 responses"
    );
    assert_eq!(
        caddy_process.id(),
        caddy_pid,
        "Caddy PID changed unexpectedly"
    );
    wait_for_health(&format!("{base_url}/health"), "--http2", "2");
    wait_for_health(&format!("{base_url}/health"), "--http1.1", "1.1");
}

/// #1032: every third-party Action is pinned to a full commit SHA with a version comment.
#[test]
fn workflow_actions_are_pinned_to_commit_sha() {
    let dir = root().join(".github/workflows");
    let mut checked = 0;
    let mut errors = Vec::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            let Some(value) = trimmed
                .strip_prefix("- uses:")
                .or_else(|| trimmed.strip_prefix("uses:"))
            else {
                continue;
            };
            let value = value.trim();
            if value.starts_with("./") {
                continue;
            }
            checked += 1;
            let (reference, comment) = value.split_once(" #").unwrap_or((value, ""));
            let sha = reference.trim().rsplit_once('@').map_or("", |(_, r)| r);
            if sha.len() != 40 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                errors.push(format!(
                    "{name}:{}: not pinned to a 40-hex SHA: {value}",
                    i + 1
                ));
            }
            if comment.trim().is_empty() {
                errors.push(format!(
                    "{name}:{}: missing version comment: {value}",
                    i + 1
                ));
            }
            if reference.starts_with("dtolnay/rust-toolchain@") {
                let indent = line.len() - trimmed.len();
                let step_indent = if trimmed.starts_with('-') {
                    indent
                } else {
                    indent.saturating_sub(2)
                };
                let has_toolchain = lines[i + 1..]
                    .iter()
                    .take_while(|l| {
                        l.trim().is_empty() || l.len() - l.trim_start().len() > step_indent
                    })
                    .any(|l| l.trim_start().starts_with("toolchain:"));
                if !has_toolchain {
                    errors.push(format!(
                        "{name}:{}: SHA-pinned dtolnay/rust-toolchain needs an explicit with: toolchain",
                        i + 1
                    ));
                }
            }
        }
    }
    assert!(checked > 0, "no third-party actions found");
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

/// #1032: operator docs must not instruct the Python Worker zipapp or the
/// pm-tools packager retired in #1014, except where a line marks it retired.
#[test]
fn docs_do_not_instruct_retired_worker_packaging() {
    let mut files = vec![
        root().join("README.md"),
        root().join("AGENTS.md"),
        root().join("CONTRIBUTING.md"),
    ];
    for entry in fs::read_dir(root().join("docs")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "md") {
            files.push(path);
        }
    }
    let retired = ["worker.pyz", "build-worker"];
    let markers = ["#1014", "retired", "退役"];
    let mut errors = Vec::new();
    for path in files.iter().filter(|p| p.exists()) {
        let text = fs::read_to_string(path).unwrap();
        for (i, line) in text.lines().enumerate() {
            if retired.iter().any(|r| line.contains(r)) && !markers.iter().any(|m| line.contains(m))
            {
                errors.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        errors.is_empty(),
        "retired Worker packaging still documented:\n{}",
        errors.join("\n")
    );
}

/// C-017: active docs must not instruct the retired PROOFMESH_FALLBACK_UPSTREAM proxy.
#[test]
fn no_ghost_fallback_upstream_in_active_docs() {
    let mut files = vec![root().join("README.md"), root().join("AGENTS.md")];
    for entry in fs::read_dir(root().join("docs")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.extension().is_some_and(|e| e == "md")
            && !name.starts_with("317-")
            && name != "493-python-inventory.md"
        {
            files.push(path);
        }
    }
    let mut hits = Vec::new();
    for path in files.iter().filter(|p| p.exists()) {
        let text = fs::read_to_string(path).unwrap();
        for (i, line) in text.lines().enumerate() {
            if line.contains("PROOFMESH_FALLBACK_UPSTREAM") {
                hits.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "ghost PROOFMESH_FALLBACK_UPSTREAM still present in active docs:\n{}",
        hits.join("\n")
    );
}

/// C-022: active operator and agent guides must not instruct retired MCP tools.
#[test]
fn no_retired_mcp_tools_in_active_guides() {
    let retired_tools = [
        "validate_parity_promotion",
        "search_success_cases",
        "check_exploration",
        "search_toolkit_catalog",
        "get_allowed_import_signatures",
        "search_task_imports",
        "claim_next_exploration",
        "claim_exploration",
        "delegate_exploration",
        "list_exploration",
        "publish_exploration",
        "resume_exploration",
        "close_exploration",
        "read_exploration_context",
        "submit_exploration_candidate",
        "apply_exploration_candidate",
        "review_exploration_candidate",
        "guide_exploration_node",
        "resolve_exploration",
        "run_red_team_audit",
        "get_metacognition_report",
        "reflect_route",
    ];
    let active_guides = [
        root().join("docs/ROLE_GUIDES.md"),
        root().join("docs/STAGING_AGENT_TEST_GUIDES.md"),
        root().join("docs/OPERATIONS_AND_DEPLOYMENT.md"),
    ];
    let mut hits = Vec::new();
    for path in active_guides {
        let text = fs::read_to_string(&path).unwrap();
        for (i, line) in text.lines().enumerate() {
            for tool in retired_tools {
                if line.contains(tool) {
                    hits.push(format!(
                        "{}:{} mentions retired tool `{tool}`: {}",
                        path.display(),
                        i + 1,
                        line.trim()
                    ));
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "retired MCP tools still instructed in active guides:\n{}",
        hits.join("\n")
    );
}

/// PR-W4-04 & DEC-29: zero orphan SHAs, zero floating @main/@dev refs, cargo --locked
/// across all workflows, and retired :participant-v1 promotion stays absent.
#[test]
fn workflows_and_bom_have_no_orphan_shas_floating_refs_or_unlocked_cargo() {
    let orphan_shas = ["7a5f0137", "35a56586", "ff7e0eb2", "595b83ec", "120c92f0"];
    let mut errors = Vec::new();

    for rel in [
        "deploy/production/release.json",
        "tests/cross_repo/workbenches-v1.json",
    ] {
        let text = fs::read_to_string(root().join(rel)).unwrap();
        for sha in orphan_shas {
            if text.contains(sha) {
                errors.push(format!("{rel}: contains orphan SHA prefix {sha}"));
            }
        }
    }

    let wf_dir = root().join(".github/workflows");
    for entry in fs::read_dir(&wf_dir).unwrap() {
        let path = entry.unwrap().path();
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = fs::read_to_string(&path).unwrap();
        for sha in orphan_shas {
            if text.contains(sha) {
                errors.push(format!("{name}: contains orphan SHA prefix {sha}"));
            }
        }
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if trimmed.contains("@main")
                || trimmed.contains("@dev")
                || trimmed == "ref: main"
                || trimmed == "ref: dev"
            {
                errors.push(format!(
                    "{name}:{}: floating branch ref: {trimmed}",
                    idx + 1
                ));
            }
            for subcmd in [
                "cargo build ",
                "cargo test ",
                "cargo check ",
                "cargo clippy ",
                "cargo run ",
                "cargo metadata ",
            ] {
                if trimmed.contains(subcmd) && !trimmed.contains("--locked") {
                    errors.push(format!(
                        "{name}:{}: cargo invocation missing --locked: {trimmed}",
                        idx + 1
                    ));
                }
            }
            if name == "participant-image.yml" && trimmed.contains(":participant-v1") {
                errors.push(format!(
                    "{name}:{}: retired :participant-v1 alias promotion must stay removed (DEC-29)",
                    idx + 1
                ));
            }
        }
    }

    assert!(
        errors.is_empty(),
        "workflow/BOM hygiene violations:\n{}",
        errors.join("\n")
    );
}
