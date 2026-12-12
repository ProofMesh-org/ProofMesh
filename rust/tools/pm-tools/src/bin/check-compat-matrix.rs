//! Cross-repository compatibility probes. Missing inputs never count as measured.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::Duration,
};
use wait_timeout::ChildExt;

#[derive(Debug, PartialEq)]
enum Probe {
    Measured,
    Skipped(String),
    Failed(String),
}
impl Probe {
    fn status(&self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Skipped(_) => "skipped",
            Self::Failed(_) => "failed",
        }
    }
    fn reason(&self) -> Option<&str> {
        match self {
            Self::Measured => None,
            Self::Skipped(s) | Self::Failed(s) => Some(s),
        }
    }
}
fn setting(name: &str) -> Option<String> {
    env::var(name).ok().filter(|s| !s.is_empty())
}
fn engine(row: &Value) -> Probe {
    let Some(base) = row["engine_url_env"].as_str().and_then(setting) else {
        return Probe::Skipped("engine URL env not set".into());
    };
    let (Some(member), Some(verifier)) = (
        setting("COMPAT_CONTRACT_MEMBER_TOKEN"),
        setting("COMPAT_CONTRACT_VERIFIER_TOKEN"),
    ) else {
        return Probe::Skipped("contract tokens not set".into());
    };
    match pm_tools::host_contract::check_host_contract(&base, &member, &verifier) {
        Ok(()) => Probe::Measured,
        Err(reason) => Probe::Failed(reason),
    }
}
fn python() -> Command {
    let cmd = Command::new(
        setting("PROOFMESH_TEST_PYTHON")
            .unwrap_or_else(|| if cfg!(windows) { "python" } else { "python3" }.into()),
    );
    restricted(cmd)
}
fn restricted(mut cmd: Command) -> Command {
    cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    for key in [
        "COMPAT_CONTRACT_MEMBER_TOKEN",
        "COMPAT_CONTRACT_VERIFIER_TOKEN",
        "PROOFMESH_TOKEN",
        "PROOFMESH_DATABASE_URL",
    ] {
        cmd.env_remove(key);
    }
    cmd
}
fn run_bounded(cmd: &mut Command, label: &str) -> Probe {
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return Probe::Failed(format!("{label} could not run: {e}")),
    };
    match child.wait_timeout(Duration::from_secs(30)) {
        Ok(Some(exit)) if exit.success() => Probe::Measured,
        Ok(Some(exit)) => Probe::Failed(format!("{label} failed ({exit})")),
        other => {
            let _ = child.kill();
            let _ = child.wait();
            Probe::Failed(match other {
                Err(e) => format!("{label}: {e}"),
                _ => format!("{label} timed out after 30s"),
            })
        }
    }
}
fn hash(path: &Path) -> io::Result<String> {
    let mut sha = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}
fn artifact(label: &str, path: Option<&str>) -> Probe {
    let Some(path) = path.filter(|s| !s.is_empty()) else {
        return Probe::Skipped(format!("{label} artifact not registered"));
    };
    let file = Path::new(path);
    if label != "worker" && file.is_dir() {
        return Probe::Measured;
    }
    if !file.is_file() {
        return Probe::Skipped(format!("{label} artifact missing: {path}"));
    }
    if label == "worker" && !fs::File::open(file).is_ok_and(|f| zip::ZipArchive::new(f).is_ok()) {
        return Probe::Failed(format!("worker artifact is not a pyz zip: {path}"));
    }
    let sidecar = PathBuf::from(format!("{path}.sha256"));
    if sidecar.is_file() {
        let expected = fs::read_to_string(sidecar).ok();
        let actual = hash(file);
        if !actual.is_ok_and(|s| {
            Some(s.as_str())
                == expected
                    .as_deref()
                    .and_then(|s| s.split_whitespace().next())
        }) {
            let role = if label == "worker" {
                "worker.pyz".to_owned()
            } else {
                format!("{label} artifact")
            };
            return Probe::Failed(format!("{role} sha256 mismatch: {path}"));
        }
    }
    if label == "client" && file.extension().is_some_and(|s| s == "pyz") {
        return run_bounded(
            python().arg("-I").arg(file).arg("--version"),
            "client --version",
        );
    }
    Probe::Measured
}
fn web(base: &str) -> Probe {
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return Probe::Failed("web client unavailable".into());
    };
    for path in ["/index.html", "/manifest.json"] {
        let Ok(response) = client
            .get(format!("{}{path}", base.trim_end_matches('/')))
            .send()
        else {
            return Probe::Failed(format!("web {path} probe failed"));
        };
        if response.status().as_u16() != 200 {
            return Probe::Failed(format!("web {path} got {}", response.status().as_u16()));
        }
        if path.ends_with(".json") && serde_json::from_reader::<_, Value>(response).is_err() {
            return Probe::Failed(format!("web {path} returned invalid JSON"));
        }
    }
    Probe::Measured
}
fn worker(row: &Value) -> Probe {
    if row["worker_build"] != true {
        return artifact("worker", row["worker_artifact"].as_str());
    }
    let Ok(dir) = tempfile::tempdir() else {
        return Probe::Failed("worker temporary directory unavailable".into());
    };
    // Reuse this executable so a standalone matrix still has the Rust builder.
    let Ok(exe) = env::current_exe() else {
        return Probe::Failed("worker build executable unavailable".into());
    };
    let outcome = run_bounded(
        restricted(Command::new(exe))
            .arg("--build-worker")
            .arg("--out")
            .arg(dir.path()),
        "worker build",
    );
    if outcome != Probe::Measured {
        return outcome;
    }
    match artifact("worker", dir.path().join("worker.pyz").to_str()) {
        Probe::Skipped(reason) => Probe::Failed(reason),
        result => result,
    }
}
fn report(manifest: &Value) -> Result<(String, bool), String> {
    if manifest["schema"] != 1 {
        return Err("unsupported manifest schema".into());
    }
    let rows = manifest["combinations"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or("missing combinations")?;
    let mut report = format!(
        "{:<28} {:<9} {:<9} {:<9} {:<9} reason",
        "combination", "engine", "web", "client", "worker"
    );
    let mut failed = false;
    for row in rows {
        for field in ["id", "engine", "web_ref", "client_ref", "worker_ref"] {
            if row[field].as_str().is_none_or(|s| s.trim().is_empty()) {
                return Err(format!("missing required field {field}"));
            }
        }
        let id = row["id"].as_str().unwrap();
        let local = |label: &str| {
            artifact(
                label,
                setting(&format!("COMPAT_{}_ARTIFACT", label.to_ascii_uppercase()))
                    .as_deref()
                    .or_else(|| row[format!("{label}_artifact")].as_str()),
            )
        };
        let cells = [
            engine(row),
            setting("COMPAT_WEB_BASE_URL").map_or_else(|| local("web"), |url| web(&url)),
            local("client"),
            worker(row),
        ];
        failed |= cells.iter().any(|p| matches!(p, Probe::Failed(_)));
        let notes: Vec<_> = cells.iter().filter_map(Probe::reason).collect();
        report += &format!("\n{id:<28} ");
        for cell in &cells {
            report += &format!("{:<9} ", cell.status());
        }
        report += &if notes.is_empty() {
            "-".to_owned()
        } else {
            notes.join("; ")
        };
    }
    Ok((report, failed))
}
fn main() -> ExitCode {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--build-worker")) {
        return pm_tools::worker_bundle::run_with(env::args().skip(2));
    }
    let input = fs::read("docs/compat-manifest.json")
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()));
    match input.as_ref().map_err(Clone::clone).and_then(report) {
        Ok((lines, false)) => {
            println!("{lines}\nskeleton mode: missing artifacts report skipped, nothing gated");
            ExitCode::SUCCESS
        }
        Ok((lines, true)) => {
            println!("{lines}\nmatrix has failed column(s); exiting non-zero");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("check-compat-matrix: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_fields_fail_before_any_probe() {
        for bad in [
            json!({"schema":2}),
            json!({"schema":1,"combinations":[]}),
            json!({"schema":1,"combinations":[{"id":"partial"}]}),
        ] {
            assert!(report(&bad).is_err());
        }
    }

    #[test]
    fn missing_artifact_is_distinct_from_corruption() {
        assert!(matches!(artifact("worker", None), Probe::Skipped(_)));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("worker.pyz");
        assert!(matches!(
            artifact("worker", file.to_str()),
            Probe::Skipped(_)
        ));
        fs::write(&file, b"not a zip").unwrap();
        assert!(matches!(
            artifact("worker", file.to_str()),
            Probe::Failed(_)
        ));
        zip::ZipWriter::new(fs::File::create(&file).unwrap())
            .finish()
            .unwrap();
        let sidecar = dir.path().join("worker.pyz.sha256");
        for invalid in ["", "0000"] {
            fs::write(&sidecar, invalid).unwrap();
            assert!(matches!(
                artifact("worker", file.to_str()),
                Probe::Failed(_)
            ));
        }
        fs::write(sidecar, format!("{}  worker.pyz\n", hash(&file).unwrap())).unwrap();
        assert_eq!(artifact("worker", file.to_str()), Probe::Measured);
    }
}
