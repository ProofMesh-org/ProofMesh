//! Unix one-shot sender for a prepared, operator-selected source intent.
use crate::gateway_status::{read_command, read_status_at, MAX_OUTPUT_BYTES, MAX_TIMEOUT};
use pm_data::{
    goldbach_intent::{PreparedSource, Sender},
    PgPoolHandle,
};
use pm_domain::{
    goldbach_gap::{public_gap, PublicGap},
    goldbach_sources::submission_sources,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Read,
    os::unix::{fs::OpenOptionsExt, io::AsRawFd},
    path::{Path, PathBuf},
    time::Duration,
};

fn regular(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

pub fn lease(checkout: &Path) -> Option<Value> {
    let git = checkout.join(".git");
    if !git.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    serde_json::from_slice(&regular(
        &git.join("goldbach-lease.json"),
        MAX_OUTPUT_BYTES,
    )?)
    .ok()
}

fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    read_command(
        Path::new("/usr/bin/git"),
        dir,
        Duration::from_secs(10),
        args,
        MAX_OUTPUT_BYTES,
        None,
    )
    .ok()
    .map(|(bytes, _stderr)| bytes)
}

fn canonical_gap(raw: &Value) -> Option<(PublicGap, String)> {
    let mut gap = raw.clone();
    let file = gap["file"].as_str().filter(|s| !s.is_empty())?.to_owned();
    if !gap["module"].as_str().is_some_and(|s| !s.is_empty()) {
        let stripped = file.strip_prefix("lean/").unwrap_or(&file);
        let module = stripped
            .strip_suffix(".lean")
            .unwrap_or(stripped)
            .replace('/', ".");
        gap["module"] = Value::String(module);
    }
    if gap
        .get("shared_prelude")
        .is_some_and(|p| !p.is_null() && p != "")
    {
        return None;
    }
    let mut contract = public_gap(&gap).ok()?;
    let expected_file = format!("lean/{}.lean", contract.module_name.replace('.', "/"));
    if file != expected_file {
        return None;
    }
    if let Err(index) = contract
        .imports
        .binary_search_by(|s| s.as_str().cmp("Mathlib"))
    {
        contract.imports.insert(index, "Mathlib".into());
    }
    Some((contract, file))
}

fn verify(dir: &Path, p: &PreparedSource) -> Option<Value> {
    let l = lease(dir)?;
    let base = l["base"].as_str()?;
    let branch = l["branch"].as_str()?;
    let token = l["token"].as_str()?;
    if token.len() != 43
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || base.len() != 40
        || !base.bytes().all(|c| c.is_ascii_hexdigit())
        || branch.is_empty()
        || p.claim_branch
            .as_deref()
            .is_some_and(|expected| expected != branch)
        || l["kind"] != "prove"
        || l["problem"] != "goldbach"
        || !l["handle"].as_str()?.eq_ignore_ascii_case(&p.account)
        || ["requested", "submitted_head", "agent", "pending_token"]
            .iter()
            .any(|k| l.get(*k).is_some())
        || ["direct", "cancelled"]
            .iter()
            .any(|k| l.get(*k).is_some_and(|v| v != false))
        || l.get("compile_profile").is_some_and(|v| v != "auto")
        || canonical_gap(&l["gap"])? != canonical_gap(&p.gap)?
        || git(dir, &["branch", "--show-current"])? != format!("{branch}\n").as_bytes()
        || git(dir, &["rev-parse", "HEAD"])? != format!("{}\n", p.head).as_bytes()
        || !git(
            dir,
            &[
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )?
        .is_empty()
    {
        return None;
    }
    let mut expected: BTreeMap<_, _> = submission_sources(&p.target, &p.source, "source")
        .ok()?
        .into_iter()
        .collect();
    let raw = git(
        dir,
        &[
            "diff",
            "--raw",
            "--no-renames",
            "--no-abbrev",
            "--ignore-submodules=none",
            "-z",
            base,
            &p.head,
            "--",
        ],
    )?;
    let mut fields = std::str::from_utf8(&raw).ok()?.split_terminator('\0');
    while let Some(meta) = fields.next() {
        let path = fields.next()?;
        let contents = expected.remove(path)?;
        let parts = meta.split_ascii_whitespace().collect::<Vec<_>>();
        let [":000000", "100644", _, blob, "A"] = parts.as_slice() else {
            return None;
        };
        let file = dir.join(path);
        if file.canonicalize().ok()? != file
            || regular(&file, contents.len())? != contents.as_bytes()
            || git(dir, &["cat-file", "blob", blob])? != contents.as_bytes()
        {
            return None;
        }
    }
    expected.is_empty().then_some(l)
}

/// Hold the legacy state lock through reconciliation. The database sender
/// session is released after submit so even a single-connection pool works.
pub struct Dispatch {
    _lock: File,
    pub checkout: PathBuf,
    pub key: String,
}
const INVALID: &str = "dispatch preconditions not met";
const UNKNOWN: &str = "upload unconfirmed; reconcile before any retry";

pub enum Action<'a> {
    Stage { head: &'a str },
    Send { key: &'a str },
}

/// Blocking command calls are confined to the standalone command process.
pub async fn dispatch(
    pool: &PgPoolHandle,
    cli: &Path,
    state: &Path,
    id: &str,
    action: Action<'_>,
    apply: bool,
) -> Result<Dispatch, &'static str> {
    if !pm_domain::is_goldbach_gap_id(id)
        || id.len() > 200
        || !cli.is_absolute()
        || !state.is_absolute()
        || cli.canonicalize().as_deref().ok() != Some(cli)
        || !cli.is_file()
        || cli.starts_with(state)
        || state.canonicalize().as_deref().ok() != Some(state)
        || (apply && std::env::var("PROOFMESH_GOLDBACH_SENDER").as_deref() != Ok("source-v2"))
    {
        return Err(INVALID);
    }
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join("gateway.lock"))
        .map_err(|_| INVALID)?;
    // SAFETY: lock owns the live descriptor until the returned guard drops.
    if !lock.metadata().map_err(|_| INVALID)?.is_file()
        || unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
    {
        return Err("gateway state unavailable");
    }
    // Resolve attribution before taking the dedicated session, also for pools
    // limited to one connection. Existing intents retain their frozen credits.
    let credits = if matches!(action, Action::Stage { .. }) {
        use pm_service::goldbach::{GoldbachGatewayService, GoldbachGatewaySurface};
        let repo = pm_data::PgRepositories::new(pool.clone());
        GoldbachGatewayService::new(repo.clone(), repo, false)
            .goldbach_credits(id)
            .await
            .map_err(|_| INVALID)?
    } else {
        Value::Null
    };
    let mut sender = Sender::acquire(pool)
        .await
        .map_err(|_| "sender unavailable")?;
    let p = match action {
        Action::Stage { head } => {
            sender
                .first_source(
                    id,
                    head,
                    credits["primary_model"].as_str().ok_or(INVALID)?,
                    credits["primary_harness"].as_str().ok_or(INVALID)?,
                )
                .await
        }
        Action::Send { .. } => sender.prepare(id).await,
    }
    .map_err(|_| INVALID)?;
    let key = p.key().map_err(|_| INVALID)?;
    let dir = state.join(if p.attempt == 0 {
        id.to_owned()
    } else {
        format!("{id}.{}", p.attempt)
    });
    if matches!(action, Action::Send{key:expected} if expected!=key)
        || dir.canonicalize().as_ref().ok() != Some(&dir)
    {
        return Err(INVALID);
    }
    let site = reqwest::Url::parse(&std::env::var("GOLDBACH_SITE").map_err(|_| INVALID)?)
        .map_err(|_| INVALID)?;
    let before = verify(&dir, &p).ok_or(INVALID)?;
    let status = read_status_at(cli, &dir, site.as_str()).map_err(|_| INVALID)?;
    if status["state"] != "working"
        || status["gap"] != id
        || status["kind"] != "prove"
        || !status["handle"]
            .as_str()
            .ok_or(INVALID)?
            .eq_ignore_ascii_case(&p.account)
        || !(status["submission_id"].is_null() || status["submission_id"] == "")
        || verify(&dir, &p).as_ref() != Some(&before)
    {
        return Err(INVALID);
    }
    if apply && matches!(action, Action::Stage { .. }) {
        sender
            .stage(&p, pm_router::now_seconds())
            .await
            .map_err(|_| INVALID)?;
    } else if apply {
        sender
            .reserve(&p, pm_router::now_seconds())
            .await
            .map_err(|_| INVALID)?
            .ok_or(INVALID)?;
        // A lost response, nonzero exit or invalid receipt cannot authorize retry.
        read_command(
            cli,
            &dir,
            MAX_TIMEOUT,
            &["submit", "--model", &p.model, "--harness", &p.harness],
            MAX_OUTPUT_BYTES,
            Some(site.as_str().trim_end_matches('/')),
        )
        .map_err(|_| UNKNOWN)?;
    }
    Ok(Dispatch {
        _lock: lock,
        key,
        checkout: dir,
    })
}

#[test]
fn checkout_only_accepts_equivalent_frozen_contracts() {
    let mut gap = serde_json::json!({"id":"L-example","file":"lean/Conjectures/Test/Demo.lean","statement":"True","module":null});
    let expected = canonical_gap(&gap).unwrap();
    gap["module"] = "".into();
    gap["shared_prelude"] = "".into();
    gap["imports"] = serde_json::json!(["Mathlib", "Mathlib"]);
    assert_eq!(canonical_gap(&gap).unwrap(), expected);
    gap["statement"] = "False".into();
    assert_ne!(canonical_gap(&gap).unwrap(), expected);
    gap["module"] = "Conjectures.Test.Other".into();
    assert!(canonical_gap(&gap).is_none());
}
