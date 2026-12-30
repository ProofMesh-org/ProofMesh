#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn host_marker_rename_routes_existing_http_connections_without_reload() {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        time::{Duration, Instant},
    };

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let socket = base.join("front.sock");
    let blue = base.join("host-route-blue");
    let green = base.join("host-route-green");
    let template = template("production/host-markers.caddy");
    assert_eq!(proxies(&template), ["127.0.0.1:8788", "127.0.0.1:8789"]);
    // All three listeners are isolated Unix sockets. Only replace the upstream
    // addresses so the marker lookup, fallback and headers use the real template.
    let router = template
        .replace(
            "127.0.0.1:8788",
            "unix/{$PROOFMESH_PRODUCTION_ROOT}/blue.sock",
        )
        .replace(
            "127.0.0.1:8789",
            "unix/{$PROOFMESH_PRODUCTION_ROOT}/green.sock",
        );
    fs::write(base.join("host-markers.caddy"), router).unwrap();
    fs::write(
        base.join("host-upstream.caddy"),
        "import host-markers.caddy\n",
    )
    .unwrap();
    let config = base.join("Caddyfile");
    fs::write(
        &config,
        r#"{
    admin off
    auto_https off
}
http://:8080 {
    bind unix/{$PROOFMESH_PRODUCTION_ROOT}/front.sock
    import host-upstream.caddy
}
http://:8081 {
    bind unix/{$PROOFMESH_PRODUCTION_ROOT}/blue.sock
    respond "blue {method} {uri}"
}
http://:8082 {
    bind unix/{$PROOFMESH_PRODUCTION_ROOT}/green.sock
    respond "green {method} {uri}"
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
    let probe = |request: &str, during_headers: &dyn Fn()| {
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(stream, "{request} HTTP/1.1\r\nHost: localhost:8080\r\n").unwrap();
        during_headers();
        stream.write_all(b"Connection: close\r\n\r\n").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    };
    let runtime = "GET /api/runtime?pm_route_probe=1";
    assert!(probe(runtime, &|| {}).starts_with("HTTP/1.1 503"));
    fs::write(&blue, "").unwrap();
    for (from, to, selected) in [(&blue, &green, "green"), (&green, &blue, "blue")] {
        let reply = probe(runtime, &|| fs::rename(from, to).unwrap());
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(reply.ends_with(&format!("{selected} {runtime}")), "{reply}");
        assert!(reply
            .to_lowercase()
            .contains(&format!("\r\nx-proofmesh-route: {selected}\r\n")));
        let mcp = probe("POST /mcp", &|| {});
        assert!(mcp.ends_with(&format!("{selected} POST /mcp")), "{mcp}");
        assert!(!mcp.to_lowercase().contains("x-proofmesh-route:"));
    }
    assert!(server.0.try_wait().unwrap().is_none());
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
