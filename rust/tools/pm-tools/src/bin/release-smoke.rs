//! Authenticate the Host, optionally check independent Verifier `/healthz`,
//! then probe the exact candidate digest's `pm-worker` CLI contract offline.
use reqwest::{redirect::Policy, Client, StatusCode, Url};
use serde_json::Value;
use std::{
    env, fs,
    path::PathBuf,
    process::{ExitCode, ExitStatus, Stdio},
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const USAGE: &str = "release-smoke --image IMAGE --digest sha256:HEX [--url HOST] [--verifier-url VERIFIER] [--token-file FILE | --token-env NAME] [--timeout SECONDS]";
const MAX_JSON: usize = 1024 * 1024;

struct Args {
    image: String,
    digest: String,
    url: String,
    verifier_url: Option<String>,
    token_file: Option<PathBuf>,
    token_env: String,
    timeout: u64,
}

fn args() -> Result<Option<Args>, &'static str> {
    let verifier_url = env::var("SMOKE_VERIFIER_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut opts = Args {
        image: String::new(),
        digest: String::new(),
        url: env::var("PROOFMESH_URL").unwrap_or_default(),
        verifier_url,
        token_file: None,
        token_env: "PROOFMESH_TOKEN".into(),
        timeout: 600,
    };
    let mut input = env::args().skip(1);
    while let Some(arg) = input.next() {
        if arg == "--help" || arg == "-h" {
            return Ok(None);
        }
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v.to_owned())));
        let value = inline
            .or_else(|| input.next().filter(|s| !s.starts_with("--")))
            .ok_or(USAGE)?;
        match key {
            "--image" => opts.image = value,
            "--digest" => opts.digest = value,
            "--url" => opts.url = value,
            "--verifier-url" => opts.verifier_url = Some(value),
            "--token-file" => opts.token_file = Some(value.into()),
            "--token-env" => opts.token_env = value,
            "--timeout" => opts.timeout = value.parse().map_err(|_| USAGE)?,
            _ => return Err(USAGE),
        }
    }
    if opts.image.is_empty() || opts.digest.is_empty() {
        return Err(USAGE);
    }
    Ok(Some(opts))
}

fn target(raw: &str) -> Result<Url, String> {
    const BAD: &str =
        "Host base URL must be HTTPS (or loopback HTTP) without user info, query, or fragment";
    let (_, rest) = raw.split_once("://").ok_or(BAD)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err(BAD.into());
    }
    let url = Url::parse(raw).map_err(|_| BAD)?;
    if url.query().is_some() || url.fragment().is_some() || url.host().is_none() {
        return Err(BAD.into());
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" => {
            let host = authority
                .strip_prefix("[::1]")
                .map(|_| "::1")
                .unwrap_or_else(|| authority.split(':').next().unwrap_or_default());
            if host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "::1") {
                Ok(url)
            } else {
                Err(BAD.into())
            }
        }
        _ => Err(BAD.into()),
    }
}

fn token(opts: &Args) -> Result<String, String> {
    let source = if let Some(file) = &opts.token_file {
        fs::read_to_string(file).map_err(|_| "cannot read token file")?
    } else {
        env::var(&opts.token_env)
            .map_err(|_| "no token: pass --token-file or set the token environment variable")?
    };
    let value = source.trim();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("invalid or empty token".into());
    }
    Ok(value.to_owned())
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

async fn read_json_response(
    mut response: reqwest::Response,
    failed: &'static str,
) -> Result<Value, String> {
    if response.status() != StatusCode::OK {
        return Err(failed.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| failed)? {
        if bytes.len() + chunk.len() > MAX_JSON {
            return Err(failed.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| failed.into())
}

fn validate_health_report(report: &Value) -> Result<(), String> {
    const FAILED: &str = "authenticated pm-host health check failed";
    if report["ok"].as_bool() != Some(true) {
        return Err(FAILED.into());
    }
    if report["version"]
        .as_str()
        .is_none_or(|v| v.trim().is_empty())
    {
        return Err("missing Host version".into());
    }
    if report["api_mode"]
        .as_str()
        .is_none_or(|v| v.trim().is_empty())
        || report["database_backend"]
            .as_str()
            .is_none_or(|v| v.trim().is_empty())
    {
        return Err(FAILED.into());
    }
    Ok(())
}

async fn health(url: &Url, token: &str) -> Result<(), String> {
    const FAILED: &str = "authenticated pm-host health check failed";
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(|_| FAILED)?;
    let endpoint = format!("{}/api/health", url.as_str().trim_end_matches('/'));
    let response = client
        .get(endpoint)
        .header("Accept", "application/json")
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| FAILED)?;
    let report = read_json_response(response, FAILED).await?;
    validate_health_report(&report)
}

async fn verifier_health(url: &Url) -> Result<(), String> {
    const FAILED: &str = "independent verifier /healthz check failed";
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(|_| FAILED)?;
    let endpoint = format!("{}/healthz", url.as_str().trim_end_matches('/'));
    let response = client
        .get(endpoint)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|_| FAILED)?;
    let report = read_json_response(response, FAILED).await?;
    if report["ok"].as_bool() != Some(true) {
        return Err(FAILED.into());
    }
    Ok(())
}

fn check_version(raw: &[u8]) -> Result<String, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "version output is not valid UTF-8")?;
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty()
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.chars().any(char::is_control)
    {
        return Err("invalid pm-worker --version output".into());
    }
    Ok(trimmed.to_owned())
}

fn check_bundle_info(raw: &[u8], expected_version: &str) -> Result<(), String> {
    let doc: Value =
        serde_json::from_slice(raw).map_err(|_| "bundle-info produced no valid JSON on stdout")?;
    if doc["schema"].as_u64().is_none_or(|s| s < 2) {
        return Err("bundle-info schema must be >= 2".into());
    }
    if doc["artifact"].as_str() != Some("pm-worker") {
        return Err("bundle-info artifact must be pm-worker".into());
    }
    if doc["worker_version"].as_str() != Some(expected_version) {
        return Err("bundle-info worker_version does not match --version".into());
    }
    let meta = &doc["files"]["pm-worker"];
    if !meta["sha256"].as_str().is_some_and(is_sha256_hex) {
        return Err("bundle-info missing valid pm-worker sha256".into());
    }
    if meta["size"].as_u64().is_none_or(|size| size == 0) {
        return Err("bundle-info missing positive pm-worker size".into());
    }
    Ok(())
}

async fn cleanup_container(name: &str) {
    let mut cmd = Command::new("docker");
    cmd.args(["rm", "-f", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let _ = timeout(Duration::from_secs(5), cmd.status()).await;
}

async fn run_container(
    opts: &Args,
    name: &str,
    worker_args: &[&str],
) -> Result<(ExitStatus, Vec<u8>), String> {
    let mut child = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--name",
            name,
            "--network=none",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
        ])
        .arg(format!("{}@{}", opts.image, opts.digest))
        .args(worker_args)
        .env_remove("PROOFMESH_TOKEN")
        .env_remove(&opts.token_env)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "docker run failed")?;
    let stdout = child.stdout.take().ok_or("cannot capture probe output")?;
    let mut bytes = Vec::new();
    let read_and_wait = async {
        stdout
            .take((MAX_JSON + 1) as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| "cannot read probe output")?;
        if bytes.len() > MAX_JSON {
            return Err("probe report exceeds size limit");
        }
        child.wait().await.map_err(|_| "cannot wait for probe")
    };
    let status = match timeout(Duration::from_secs(opts.timeout), read_and_wait).await {
        Ok(Ok(status)) => status,
        Ok(Err(reason)) => {
            let _ = child.kill().await;
            cleanup_container(name).await;
            return Err(reason.into());
        }
        Err(_) => {
            let _ = child.kill().await;
            cleanup_container(name).await;
            return Err(format!("probe timed out after {}s", opts.timeout));
        }
    };
    Ok((status, bytes))
}

async fn run_image_probes(opts: &Args) -> Result<String, String> {
    let mut random = [0; 12];
    getrandom::getrandom(&mut random).map_err(|_| "cannot generate probe ID")?;
    let base = format!("release-smoke-{}", hex::encode(random));

    let (ver_status, ver_out) = run_container(opts, &format!("{base}-ver"), &["--version"]).await?;
    if !ver_status.success() {
        return Err(format!("--version probe exited with {ver_status}"));
    }
    let version = check_version(&ver_out)?;

    let (info_status, info_out) =
        run_container(opts, &format!("{base}-info"), &["--bundle-info"]).await?;
    if !info_status.success() {
        return Err(format!("--bundle-info probe exited with {info_status}"));
    }
    check_bundle_info(&info_out, &version)?;

    let (hc_status, _) = run_container(opts, &format!("{base}-hc"), &["--healthcheck"]).await?;
    if hc_status.code() != Some(1) {
        return Err(format!(
            "--healthcheck negative probe expected exit 1 without heartbeat, got {hc_status}"
        ));
    }

    Ok(version)
}

async fn run(opts: Args) -> Result<(), String> {
    let image_char = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !opts.image.bytes().next().is_some_and(image_char)
        || !opts
            .image
            .bytes()
            .all(|b| image_char(b) || b"./_-".contains(&b))
    {
        return Err("invalid image reference".into());
    }
    if !opts
        .digest
        .strip_prefix("sha256:")
        .is_some_and(is_sha256_hex)
    {
        return Err("digest must be 'sha256:' followed by 64 lowercase hex characters".into());
    }
    let url = target(&opts.url)?;
    let verifier_url = opts.verifier_url.as_deref().map(target).transpose()?;
    let token = token(&opts)?;
    health(&url, &token).await?;
    println!("authenticated pm-host health check passed");
    if let Some(v_url) = &verifier_url {
        verifier_health(v_url).await?;
        println!("independent verifier /healthz check passed");
    }
    let version = run_image_probes(&opts).await?;
    println!("smoke PASS: pm-worker {version} passed --version, --bundle-info, and --healthcheck");
    println!("note: full release verification additionally runs real Lean + Compose e2e (scripts/e2e_participant.py)");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match args() {
        Ok(None) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Err(usage) => {
            eprintln!("{usage}");
            ExitCode::from(2)
        }
        Ok(Some(opts)) => match run(opts).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("release smoke FAILED: {error}");
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricts_cleartext_and_rejects_ambiguous_targets() {
        for good in [
            "https://host.example/path",
            "http://localhost:7777",
            "http://127.0.0.1/root",
            "http://[::1]:4444",
        ] {
            assert!(target(good).is_ok());
        }
        for bad in [
            "http://example.test",
            "https://user@host.test",
            "https://@host.test",
            "https://host.test/path?q=1",
            "https://host.test/#frag",
            "http://127.0.0.1\\@example.test",
            "http://2130706433",
            "http://localhost.evil.test",
            "ftp://host.test",
        ] {
            assert!(target(bad).is_err());
        }
    }

    #[test]
    fn validates_version_and_bundle_info_contract() {
        assert_eq!(check_version(b"0.1.0\n").unwrap(), "0.1.0");
        for bad in [
            &b""[..],
            &b"\n"[..],
            &b"0.1.0\nextra\n"[..],
            &b"0.1\x07"[..],
        ] {
            assert!(check_version(bad).is_err());
        }
        let sha = "a".repeat(64);
        let good = serde_json::json!({
            "schema": 2,
            "artifact": "pm-worker",
            "worker_version": "0.1.0",
            "files": {
                "pm-worker": {
                    "sha256": sha,
                    "size": 1024
                }
            }
        });
        assert!(check_bundle_info(good.to_string().as_bytes(), "0.1.0").is_ok());
        assert!(check_bundle_info(good.to_string().as_bytes(), "0.2.0").is_err());

        let mut bad_schema = good.clone();
        bad_schema["schema"] = 1.into();
        assert!(check_bundle_info(bad_schema.to_string().as_bytes(), "0.1.0").is_err());

        let mut bad_artifact = good.clone();
        bad_artifact["artifact"] = "other".into();
        assert!(check_bundle_info(bad_artifact.to_string().as_bytes(), "0.1.0").is_err());

        let mut bad_sha = good.clone();
        bad_sha["files"]["pm-worker"]["sha256"] = "not-hex".into();
        assert!(check_bundle_info(bad_sha.to_string().as_bytes(), "0.1.0").is_err());

        let mut bad_size = good;
        bad_size["files"]["pm-worker"]["size"] = 0.into();
        assert!(check_bundle_info(bad_size.to_string().as_bytes(), "0.1.0").is_err());
    }

    #[test]
    fn validates_live_pm_host_health_contract() {
        let live = serde_json::json!({
            "ok": true,
            "version": "4.2.1",
            "api_mode": "headless",
            "database_backend": "postgresql",
            "backend": "lean",
            "verifier_mode": "remote",
            "roles": ["draft_verifier"],
            "role": "draft_verifier",
            "member_id": "smoke",
            "l1_sandbox": "remote",
            "unsafe_host_l1": false,
            "metacognition": false
        });
        assert!(validate_health_report(&live).is_ok());

        for bad in [
            serde_json::json!({"ok": false, "version": "4.2.1", "api_mode": "headless", "database_backend": "postgresql"}),
            serde_json::json!({"ok": true, "version": " ", "api_mode": "headless", "database_backend": "postgresql"}),
            serde_json::json!({"ok": true, "version": "4.2.1"}),
            serde_json::json!({"component": "pm-host", "version": "fixture"}),
        ] {
            assert!(
                validate_health_report(&bad).is_err(),
                "expected invalid health report rejection for {bad}"
            );
        }
    }
}
