//! Authenticate the Host, optionally check independent Verifier `/healthz`,
//! then probe the exact candidate digest's `pm-worker` CLI contract offline.

mod health;
mod image;
#[cfg(test)]
mod tests;

use health::{health, target, verifier_health};
use image::run_image_probes;
use std::{env, fs, path::PathBuf, process::ExitCode};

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
