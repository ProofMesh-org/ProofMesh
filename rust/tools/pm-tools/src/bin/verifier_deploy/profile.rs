use super::Result;
use pm_service::verifier::client::{
    is_valid_lean_toolchain, is_valid_verifier_identifier as id, validate_origin,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder},
    io::Write,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
};

// The build capability alone cannot distinguish the two execution environments.
pub(super) const LANES: [&str; 5] = ["AXIOMS", "L2", "BUILD_L1", "BUILD_L2", "CERTIFICATE"];

pub(super) fn route(lane: &str) -> Result<(&'static str, &'static str)> {
    match lane {
        "AXIOMS" => Ok(("lean4:axioms", "audit")),
        "L2" => Ok(("lean4:l2", "preflight")),
        "BUILD_L1" | "BUILD_L2" => Ok(("lean4:module-build", "module_build")),
        "CERTIFICATE" => Ok(("lean4:certificate", "certificate")),
        _ => Err("unsupported delivery lane"),
    }
}

pub(super) fn slug(lane: &str) -> String {
    lane.to_ascii_lowercase().replace('_', "-")
}

pub(super) fn module(name: &str) -> bool {
    name.len() <= 256
        && name.split('.').all(|s| {
            let mut it = s.bytes();
            it.next().is_some_and(|c| c.is_ascii_alphabetic())
                && it.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
}

pub(super) fn digest(s: &str, size: usize) -> bool {
    s.len() == size
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && s.bytes().any(|b| b != b'0')
}

// A restricted alphabet is shared by the renderer and the Host selector.
// Never evaluate an env file in a shell.
pub(super) fn plain(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-_.,:+[]".contains(&b))
}

fn absolute(s: &str) -> bool {
    s.starts_with('/')
        && !s.contains(['[', ']'])
        && plain(s)
        && s[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
}

pub(super) fn origin(url: &str) -> Result<String> {
    if !plain(url) || url.contains("/../") || url.ends_with("/..") {
        return Err("invalid service origin");
    }
    validate_origin(url).map_err(|_| "expected HTTPS or loopback HTTP origin")
}

fn private_dir(path: &Path) -> Result<()> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|_| "create a fresh private output directory")
}

pub(super) fn private_read(path: &Path) -> Result<Vec<u8>> {
    let info = path
        .symlink_metadata()
        .map_err(|_| "private file missing")?;
    if !info.is_file() || info.permissions().mode() & 0o077 != 0 || info.len() > 65536 {
        return Err("expected a small, private regular file (0600)");
    }
    fs::read(path).map_err(|_| "cannot read private file")
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or("missing output directory")?;
    let mut file = tempfile::NamedTempFile::new_in(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
    .map_err(|_| "cannot stage private file")?;
    file.write_all(bytes)
        .and_then(|()| file.as_file().sync_all())
        .map_err(|_| "cannot write private file")?;
    file.persist_noclobber(path)
        .map_err(|_| "refusing to overwrite existing output")?;
    Ok(())
}

pub(super) fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|_| "OS randomness unavailable")?;
    Ok(hex::encode(bytes))
}

type Keys = BTreeMap<String, [String; 3]>;

pub(super) fn init(file: &str) -> Result<()> {
    let mut keys = Keys::new();
    for name in LANES {
        keys.insert(name.into(), [random()?, random()?, random()?]);
    }
    write_new(
        Path::new(file),
        &serde_json::to_vec_pretty(&keys).map_err(|_| "cannot encode keys")?,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    project_id: String,
    environment: String,
    lean_bin: String,
    lake_bin: String,
    toolchain: String,
    lanes: Vec<Lane>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lane {
    name: String,
    port: u16,
    host_url: Option<String>,
    revision: String,
    manifest_sha256: String,
    memory_mb: u32,
    timeout_secs: u16,
    toolkit_bin: Option<String>,
    toolkit_repo: Option<String>,
    #[serde(default)]
    modules: Vec<String>,
}

impl Lane {
    fn extras(&self) -> Result<String> {
        match (self.name.as_str(), &self.toolkit_bin, &self.toolkit_repo) {
            ("L2", Some(bin), Some(repo)) if absolute(bin) && absolute(repo) && self.modules.is_empty() => {
                Ok(format!("PM_VERIFY_TOOLKIT_BIN={bin}\nPM_VERIFY_TOOLKIT_REPO={repo}\n"))
            }
            ("BUILD_L1" | "BUILD_L2", None, None)
                if (1..=256).contains(&self.modules.len())
                && self.modules.iter().all(|s| module(s))
                && self.modules.iter().collect::<BTreeSet<_>>().len() == self.modules.len() =>
            {
                Ok(format!("PM_VERIFY_BUILD_MODULES={}\n", self.modules.join(",")))
            }
            ("AXIOMS" | "CERTIFICATE", None, None) if self.modules.is_empty() => Ok(String::new()),
            _ => Err("only L2 needs toolkit_bin + toolkit_repo, only builds need 1..256 distinct modules"),
        }
    }
}

pub(super) fn render(plan: &str, key_file: &str, out: &str) -> Result<()> {
    let p: Profile = serde_json::from_slice(&fs::read(plan).map_err(|_| "cannot read profile")?)
        .map_err(|_| "invalid deployment profile")?;
    let keys: Keys = serde_json::from_slice(&private_read(Path::new(key_file))?)
        .map_err(|_| "invalid key file")?;
    let mut seen = BTreeSet::new();
    if keys.len() != LANES.len()
        || !LANES.iter().all(|lane| keys.contains_key(*lane))
        || !keys
            .values()
            .flatten()
            .all(|s| digest(s, 64) && seen.insert(s))
    {
        return Err("require distinct 32-byte hex secrets for all five queues");
    }
    if !id(&p.project_id)
        || !id(&p.environment)
        || p.lanes.is_empty()
        || !is_valid_lean_toolchain(&p.toolchain)
        || !absolute(&p.lean_bin)
        || !absolute(&p.lake_bin)
    {
        return Err("invalid project, deployment environment, tools or empty lanes");
    }
    let mut files = BTreeMap::new();
    let mut ports = BTreeSet::new();
    let mut urls = BTreeSet::new();
    for l in &p.lanes {
        let n = &l.name;
        let (cap, _) = route(n)?;
        let suffix = slug(n);
        let env = format!("{}:{suffix}", p.environment);
        let worker = format!("{}-{suffix}", p.project_id);
        let port = l.port;
        let local = format!("http://127.0.0.1:{port}");
        let url = origin(l.host_url.as_deref().unwrap_or(&local))?;
        if !id(&env)
            || !id(&worker)
            || port < 1024
            || matches!(port, 8788 | 8791..=8793)
            || !ports.insert(port)
            || !urls.insert(url.clone())
            || !digest(&l.revision, 40)
            || !digest(&l.manifest_sha256, 64)
            || !(1..=600).contains(&l.timeout_secs)
            || !(256..=32768).contains(&l.memory_mb)
        {
            return Err("check lane identity, unique port/origin, pinned revision and digest, memory and timeout");
        }
        let [submit, execute, key] = &keys[n];
        let prefix = format!("PM_VERIFY_{n}_");
        let host=format!("{prefix}PROJECT_ID={}\n{prefix}URL={url}\n{prefix}ENVIRONMENT={env}\n{prefix}WORKER_ID={worker}\n{prefix}SUBMIT_TOKEN={submit}\n{prefix}RECEIPT_KEY={key}\n",p.project_id);
        let shared=format!("PM_VERIFY_CAPABILITY={cap}\nPM_VERIFY_ENVIRONMENT={env}\nPM_VERIFY_WORKER_ID={worker}\nPM_VERIFY_WORKER_TOKEN={execute}\n");
        let queue=format!("{shared}PM_VERIFY_SUBMIT_TOKEN={submit}\nPM_VERIFY_RECEIPT_KEY={key}\nPM_VERIFY_BIND=127.0.0.1:{port}\nPM_VERIFY_STATE=/var/lib/pm-queue-{suffix}\n");
        let worker=format!("{shared}PM_VERIFY_URL={local}\nPM_VERIFY_LEAN_DIR=/srv/pm-lean/{suffix}\nPM_VERIFY_LEAN_BIN={}\nPM_VERIFY_LAKE_BIN={}\nPM_VERIFY_LEAN_TOOLCHAIN={}\nPM_VERIFY_PROJECT_REVISION={}\nPM_VERIFY_LAKE_MANIFEST_SHA256={}\nPM_VERIFY_LEAN_MEMORY_MB={}\nPM_VERIFY_LEAN_TIMEOUT_SECS={}\n{}",
            p.lean_bin,p.lake_bin,p.toolchain,l.revision,l.manifest_sha256,l.memory_mb,l.timeout_secs,l.extras()?);
        for (role, contents) in [("host", host), ("queue", queue), ("worker", worker)] {
            if files
                .insert(format!("{role}/{suffix}.env"), contents)
                .is_some()
            {
                return Err("duplicate lane");
            }
        }
    }
    let root = Path::new(out);
    private_dir(root)?;
    for role in ["host", "queue", "worker"] {
        private_dir(&root.join(role))?;
    }
    for (path, contents) in files {
        write_new(&root.join(path), contents.as_bytes())?;
    }
    Ok(())
}
