use super::{is_sha256_hex, Args, MAX_JSON};
use serde_json::Value;
use std::{
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

pub(super) fn check_version(raw: &[u8]) -> Result<String, String> {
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

pub(super) fn check_bundle_info(raw: &[u8], expected_version: &str) -> Result<(), String> {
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

pub(super) async fn run_image_probes(opts: &Args) -> Result<String, String> {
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
