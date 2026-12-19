//! Authenticate the Host, then run the exact candidate digest's Worker probe once.
use reqwest::{redirect::Policy, Client, StatusCode, Url};
use serde_json::Value;
use std::{
    env, fs,
    io::Write,
    path::PathBuf,
    process::{ExitCode, Stdio},
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const USAGE: &str = "release-smoke --image IMAGE --digest sha256:HEX [--url HOST] [--token-file FILE | --token-env NAME] [--timeout SECONDS]";
const STEPS: [&str; 3] = ["heartbeat", "admission", "claim"];
const MAX_JSON: usize = 1024 * 1024;

struct Args {
    image: String,
    digest: String,
    url: String,
    token_file: Option<PathBuf>,
    token_env: String,
    timeout: u64,
}

fn args() -> Result<Option<Args>, &'static str> {
    let mut opts = Args {
        image: String::new(),
        digest: String::new(),
        url: env::var("PROOFMESH_URL").unwrap_or_default(),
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

async fn health(url: &Url, token: &str) -> Result<(), String> {
    const FAILED: &str = "authenticated pm-host health check failed";
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()
        .map_err(|_| FAILED)?;
    let endpoint = format!("{}/api/health", url.as_str().trim_end_matches('/'));
    let mut response = client
        .get(endpoint)
        .header("Accept", "application/json")
        .bearer_auth(token)
        .send()
        .await
        .map_err(|_| FAILED)?;
    if response.status() != StatusCode::OK {
        return Err(FAILED.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| FAILED)? {
        if bytes.len() + chunk.len() > MAX_JSON {
            return Err(FAILED.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let report: Value = serde_json::from_slice(&bytes).map_err(|_| FAILED)?;
    if report["component"].as_str() != Some("pm-host") {
        return Err(FAILED.into());
    }
    if report["version"]
        .as_str()
        .is_none_or(|v| v.trim().is_empty())
    {
        return Err("missing Host version".into());
    }
    Ok(())
}

fn check_report(report: Option<Value>) -> Result<bool, String> {
    let doc = report.ok_or("probe produced no JSON report on stdout")?;
    if doc["probe"].as_str() != Some("host_compatibility") {
        return Err("probe report is not a host_compatibility document".into());
    }
    let steps = doc["steps"]
        .as_object()
        .ok_or("probe report has no steps object")?;
    let mut failures = Vec::new();
    for name in STEPS {
        let step = steps
            .get(name)
            .ok_or_else(|| format!("probe report missing steps: {name}"))?;
        // The released Worker sets http_status only on failures. If a future
        // report supplies it on success, require it to corroborate the 2xx claim.
        let answered = step.get("http_status").is_none_or(|value| {
            value
                .as_u64()
                .is_some_and(|status| (200..300).contains(&status))
        });
        if step["ok"].as_bool() != Some(true) || !answered {
            failures.push(
                match step["http_status"]
                    .as_u64()
                    .filter(|s| (100..=599).contains(s))
                {
                    Some(status) => format!("{name}: HTTP {status}"),
                    None => format!("{name}: not ok"),
                },
            );
        }
    }
    if !failures.is_empty() {
        return Err(format!("probe failed — {}", failures.join("; ")));
    }
    if doc["ok"].as_bool() != Some(true) {
        return Err("probe failed — overall result is not ok".into());
    }
    Ok(steps["claim"]["claimed_job"].as_bool() == Some(true))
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

async fn run_probe(opts: &Args, token: &str) -> Result<bool, String> {
    let mut env_file = tempfile::Builder::new()
        .prefix("proofmesh-smoke-")
        .suffix(".env")
        .tempfile()
        .map_err(|_| "cannot create private probe env file")?;
    writeln!(env_file, "PROOFMESH_TOKEN={token}")
        .map_err(|_| "cannot write private probe env file")?;
    let mut random = [0; 12];
    getrandom::getrandom(&mut random).map_err(|_| "cannot generate worker ID")?;
    let id = format!("release-smoke-{}", hex::encode(random));
    let mut child = Command::new("docker")
        .args(["run", "--rm", "--name", &id, "--env-file"])
        .arg(env_file.path())
        .arg(format!("{}@{}", opts.image, opts.digest))
        .args([
            "--url",
            &opts.url,
            "--tier",
            "basic",
            "--sandbox-external",
            "--worker-id",
            &id,
            "--probe-host",
        ])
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
            cleanup_container(&id).await;
            return Err(reason.into());
        }
        Err(_) => {
            let _ = child.kill().await;
            cleanup_container(&id).await;
            return Err(format!("probe timed out after {}s", opts.timeout));
        }
    };
    let result = check_report(serde_json::from_slice(&bytes).ok());
    if !status.success() {
        let reason = result
            .err()
            .unwrap_or_else(|| "probe exited non-zero despite an ok-looking report".into());
        return Err(format!("probe exited with {status}: {reason}"));
    }
    result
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
    if !opts.digest.strip_prefix("sha256:").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err("digest must be 'sha256:' followed by 64 lowercase hex characters".into());
    }
    let url = target(&opts.url)?;
    let token = token(&opts)?;
    health(&url, &token).await?;
    println!("authenticated pm-host health check passed");
    let claimed = run_probe(&opts, &token).await?;
    println!("smoke PASS: heartbeat + admission + claim all answered 2xx");
    if claimed {
        println!("warning: the Host will reclaim the probe lease after expiry");
    }
    println!("note: the full release gate additionally requires the real-worker first-self-check acceptance (docs/IMAGE_RELEASE.md, 发布前冒烟)");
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
    fn requires_all_steps_and_overall_success() {
        let good = serde_json::json!({"probe":"host_compatibility","ok":true,"steps":{"heartbeat":{"ok":true},"admission":{"ok":true},"claim":{"ok":true}}});
        assert!(!check_report(Some(good.clone())).unwrap());
        for step in STEPS {
            let mut bad = good.clone();
            bad["steps"].as_object_mut().unwrap().remove(step);
            assert!(check_report(Some(bad)).unwrap_err().contains(step));
        }
        let mut bad = good;
        bad["ok"] = false.into();
        assert!(check_report(Some(bad)).is_err());
    }
}
