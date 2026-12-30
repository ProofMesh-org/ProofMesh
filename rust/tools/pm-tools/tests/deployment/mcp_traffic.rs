use super::{caddy, fs, template, CaddyServer, Value};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn optional_log_separates_mcp_method_and_codings_without_raw_headers() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let log = base.join("traffic.log");
    let socket = base.join("http.sock");
    fs::write(base.join("traffic.caddy"), template("traffic.caddy")).unwrap();
    fs::write(
        base.join("Caddyfile"),
        r#"{
    admin off
}
http://:8080 {
    bind unix/{$PROOFMESH_PRODUCTION_ROOT}/http.sock
    import traffic.caddy
    @odd header X-Probe odd
    header @odd Content-Encoding private-marker
    respond "ok"
}
"#,
    )
    .unwrap();
    let mut server = CaddyServer(
        caddy()
            .args(["run", "--adapter", "caddyfile", "--config"])
            .arg(base.join("Caddyfile"))
            .env("PROOFMESH_PRODUCTION_ROOT", base)
            .env("PROOFMESH_TRAFFIC_LOG", &log)
            .env("XDG_CONFIG_HOME", base.join("config"))
            .env("XDG_DATA_HOME", base.join("data"))
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while UnixStream::connect(&socket).is_err() {
        assert!(server.0.try_wait().unwrap().is_none(), "Caddy exited");
        assert!(started.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(25));
    }
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .unix_socket(socket)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let url = "http://localhost/mcp?private-marker";
    for (index, (request, method, accept, coding)) in [
        (
            client.post(url).header("Accept-Encoding", "IdEnTiTy"),
            "POST",
            "identity",
            "",
        ),
        (
            client.post(url).header("Accept-Encoding", "gzip"),
            "POST",
            "gzip",
            "",
        ),
        (
            client.post(url).header("Accept-Encoding", "gzip;q=0"),
            "POST",
            "other",
            "",
        ),
        (client.get(url), "other", "empty", ""),
        (
            client
                .post(url)
                .header("Accept-Encoding", "private-marker")
                .header("X-Probe", "odd"),
            "POST",
            "other",
            "other",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(request.send().unwrap().text().unwrap(), "ok");
        // Access logging may finish just after the client reads the body.
        let start = Instant::now();
        let row = loop {
            let text = fs::read_to_string(&log).unwrap_or_default();
            assert!(!text.contains("private-marker"));
            if let Some(row) = text
                .lines()
                .nth(index)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            {
                break row;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "missing log row");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(row["pm_route"], "mcp");
        assert_eq!(row["pm_method"], method);
        assert_eq!(row["pm_accept"], accept);
        assert_eq!(row["pm_encoding"], coding);
        for key in ["request", "resp_headers", "user_id", "bytes_read"] {
            assert!(row.get(key).is_none());
        }
    }
}
