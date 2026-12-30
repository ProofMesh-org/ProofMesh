//! Sandbox isolation and credential scrubbing for `pm-lake-merge` Lean child
//! processes, aligned with `ProofMesh-Verifier`'s `pm-executor/src/linux.rs`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(target_os = "linux")]
pub const DEFAULT_BWRAP_BIN: &str = "/usr/bin/bwrap";
pub const ENV_AUTH_TOKEN: &str = "PM_MULTI_MERGE_TOKEN";
pub const ENV_RECEIPT_KEY: &str = "PM_MULTI_MERGE_RECEIPT_KEY";

/// Isolation mode applied to every `lean` child process.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), derive(Default))]
pub enum SandboxMode {
    /// Bubblewrap namespace isolation (`--unshare-user --unshare-net
    /// --unshare-pid --unshare-ipc --unshare-uts --new-session
    /// --die-with-parent --cap-drop ALL --clearenv`), read-only rootfs and
    /// read-only project source dir, with only the separate `.olean` build dir
    /// mounted writable. Default (fail-closed) on Linux.
    Bwrap { bwrap_bin: PathBuf },
    /// Direct execution with `env_clear()`, `PR_SET_NO_NEW_PRIVS`, and
    /// `RLIMIT_CORE=0` (for outer-isolated containers, CI, or non-Linux hosts).
    #[cfg_attr(not(target_os = "linux"), default)]
    DirectUnsafe,
}

#[cfg(target_os = "linux")]
impl Default for SandboxMode {
    fn default() -> Self {
        Self::Bwrap {
            bwrap_bin: PathBuf::from(DEFAULT_BWRAP_BIN),
        }
    }
}

/// Complete sandbox configuration passed from the trusted coordinator to the
/// parallel Lean module compiler.
#[derive(Debug, Clone, Default)]
pub struct SandboxConfig {
    pub mode: SandboxMode,
    /// Host paths of credential files (e.g. `--token-file`, `--receipt-key-file`)
    /// explicitly masked inside `bwrap` via `--ro-bind /dev/null <path>` (or
    /// `--tmpfs <dir>`) so compiled Lean code can never read them.
    pub masked_secret_paths: Vec<PathBuf>,
}

/// Immediately scrubs multi-merge credential env vars from the current process
/// environment after reading them into memory, BEFORE any worker thread or
/// child process is spawned.
pub fn scrub_secret_env_vars() {
    std::env::remove_var(ENV_AUTH_TOKEN);
    std::env::remove_var(ENV_RECEIPT_KEY);
}

/// Parses `--sandbox` (`bwrap` | `direct-unsafe`) and optional `--bwrap-bin`.
pub fn parse_sandbox_config(
    sandbox_flag: Option<&str>,
    bwrap_bin_flag: Option<&str>,
    masked_secret_paths: Vec<PathBuf>,
) -> Result<SandboxConfig, String> {
    let mode = match sandbox_flag {
        None => match bwrap_bin_flag {
            Some(bin) => SandboxMode::Bwrap {
                bwrap_bin: PathBuf::from(bin),
            },
            None => SandboxMode::default(),
        },
        Some("bwrap") => {
            #[cfg(not(target_os = "linux"))]
            {
                let _ = bwrap_bin_flag;
                return Err("--sandbox bwrap is only supported on Linux".into());
            }
            #[cfg(target_os = "linux")]
            {
                let bin = PathBuf::from(bwrap_bin_flag.unwrap_or(DEFAULT_BWRAP_BIN));
                if !bin.is_absolute() {
                    return Err(format!(
                        "--bwrap-bin must be an absolute path, got {:?}",
                        bin.display()
                    ));
                }
                SandboxMode::Bwrap { bwrap_bin: bin }
            }
        }
        Some("direct-unsafe") => SandboxMode::DirectUnsafe,
        Some(other) => {
            return Err(format!(
                "invalid --sandbox {other:?}; expected \"bwrap\" or \"direct-unsafe\""
            ));
        }
    };
    Ok(SandboxConfig {
        mode,
        masked_secret_paths,
    })
}

/// Fail-closed startup probe verifying `bwrap` works with the actual Lean
/// binary, `LEAN_PATH`, work directory mounts, and secret-file masks
/// (mirrors `pm-executor/src/linux.rs::probe_bwrap` while also exercising the
/// real runtime mounts and executable).
pub fn probe_sandbox(
    config: &SandboxConfig,
    lean_bin: &Path,
    lean_path: &str,
    work_probe_root: &Path,
) -> Result<(), String> {
    let SandboxMode::Bwrap { bwrap_bin } = &config.mode else {
        return Ok(());
    };
    if !bwrap_bin.is_absolute() {
        return Err("bwrap path must be absolute".into());
    }
    let probe_tmp = tempfile::Builder::new()
        .prefix("pm-bwrap-probe-")
        .tempdir_in(work_probe_root)
        .map_err(|e| {
            format!(
                "create bwrap probe dir in {}: {e}",
                work_probe_root.display()
            )
        })?;
    let ro_dir = probe_tmp.path().join("ro");
    let rw_dir = probe_tmp.path().join("rw");
    std::fs::create_dir_all(&ro_dir).map_err(|e| format!("create bwrap probe ro dir: {e}"))?;
    std::fs::create_dir_all(&rw_dir).map_err(|e| format!("create bwrap probe rw dir: {e}"))?;
    let ro_canon = std::fs::canonicalize(&ro_dir).unwrap_or(ro_dir);
    let rw_canon = std::fs::canonicalize(&rw_dir).unwrap_or(rw_dir);

    let mut cmd = build_lean_command(
        config,
        lean_bin,
        &[OsString::from("--version")],
        &ro_canon,
        &rw_canon,
        lean_path,
    );
    let out = cmd
        .output()
        .map_err(|e| format!("failed to spawn {}: {e}", bwrap_bin.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let apparmor_restricted =
        std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .ok()
            .is_some_and(|v| v.trim() == "1");
    if apparmor_restricted {
        Err(format!(
            concat!(
                "bwrap sandbox probe failed ({}; stderr: {}); Ubuntu 24.04 AppArmor ",
                "kernel.apparmor_restrict_unprivileged_userns=1 restricts unprivileged ",
                "user namespaces — install an AppArmor profile for bwrap, run inside ",
                "an isolated container/systemd unit, or pass --sandbox direct-unsafe ",
                "ONLY when an outer sandbox already isolates this process"
            ),
            out.status, stderr
        ))
    } else {
        Err(format!(
            "bwrap sandbox probe failed ({}; stderr: {})",
            out.status, stderr
        ))
    }
}

/// Builds the exact `bwrap` argv for compiling one Lean module with:
/// - full user/net/pid/ipc/uts isolation & `--cap-drop ALL`
/// - read-only rootfs and strictly read-only `project_dir`
/// - writable access restricted solely to `build_dir`
/// - `--clearenv` with ONLY `LEAN_PATH` (and optional `LEAN_SYSROOT`)
/// - secret directories (`/etc/proofmesh`, `/run/credentials`) and explicit
///   credential files masked inside the mount namespace.
#[allow(clippy::too_many_arguments)]
pub fn build_bwrap_args(
    lean_bin: &Path,
    lean_args: &[OsString],
    project_dir: &Path,
    build_dir: &Path,
    lean_path: &str,
    lean_sysroot: Option<&Path>,
    masked_secret_paths: &[PathBuf],
) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![
        OsString::from("--unshare-user"),
        OsString::from("--unshare-net"),
        OsString::from("--unshare-pid"),
        OsString::from("--unshare-ipc"),
        OsString::from("--unshare-uts"),
        OsString::from("--new-session"),
        OsString::from("--die-with-parent"),
        OsString::from("--cap-drop"),
        OsString::from("ALL"),
        OsString::from("--ro-bind"),
        OsString::from("/"),
        OsString::from("/"),
        OsString::from("--dev"),
        OsString::from("/dev"),
        OsString::from("--proc"),
        OsString::from("/proc"),
        OsString::from("--tmpfs"),
        OsString::from("/tmp"),
    ];

    let needed_paths: Vec<PathBuf> = {
        let mut v = vec![
            project_dir.to_path_buf(),
            build_dir.to_path_buf(),
            lean_bin.to_path_buf(),
        ];
        if let Some(root) = lean_sysroot {
            v.push(root.to_path_buf());
        }
        for entry in lean_path.split(':').filter(|s| !s.is_empty()) {
            v.push(PathBuf::from(entry));
        }
        v
    };

    // Mask well-known host credential directories unless a required toolchain/work path lives under them.
    for secret_dir in [Path::new("/etc/proofmesh"), Path::new("/run/credentials")] {
        if secret_dir.is_dir() && !needed_paths.iter().any(|p| p.starts_with(secret_dir)) {
            argv.push(OsString::from("--tmpfs"));
            argv.push(secret_dir.as_os_str().to_os_string());
        }
    }

    // Re-bind required `/tmp/*` read-only paths hidden by `--tmpfs /tmp`.
    let mut seen_ro_tmp: Vec<PathBuf> = Vec::new();
    let mut push_ro_tmp = |p: &Path| {
        if p.starts_with("/tmp")
            && !p.starts_with(build_dir)
            && !seen_ro_tmp.iter().any(|existing| p.starts_with(existing))
        {
            seen_ro_tmp.push(p.to_path_buf());
            argv.push(OsString::from("--ro-bind"));
            argv.push(p.as_os_str().to_os_string());
            argv.push(p.as_os_str().to_os_string());
        }
    };
    push_ro_tmp(project_dir);
    if let Some(root) = lean_sysroot {
        push_ro_tmp(root);
    }
    push_ro_tmp(lean_bin);
    for entry in lean_path.split(':').filter(|s| !s.is_empty()) {
        push_ro_tmp(Path::new(entry));
    }

    // Mount ONLY `build_dir` writable. `project_dir` remains strictly read-only.
    argv.push(OsString::from("--bind"));
    argv.push(build_dir.as_os_str().to_os_string());
    argv.push(build_dir.as_os_str().to_os_string());

    // Mask explicit secret file/dir paths (after all other binds so they always win).
    for secret in masked_secret_paths {
        let resolved = std::fs::canonicalize(secret).unwrap_or_else(|_| secret.clone());
        if resolved.is_dir() {
            argv.push(OsString::from("--tmpfs"));
            argv.push(resolved.as_os_str().to_os_string());
        } else if resolved.is_file() {
            argv.push(OsString::from("--ro-bind"));
            argv.push(OsString::from("/dev/null"));
            argv.push(resolved.as_os_str().to_os_string());
        }
    }

    argv.push(OsString::from("--chdir"));
    argv.push(project_dir.as_os_str().to_os_string());
    argv.push(OsString::from("--clearenv"));
    argv.push(OsString::from("--setenv"));
    argv.push(OsString::from("LEAN_PATH"));
    argv.push(OsString::from(lean_path));
    if let Some(root) = lean_sysroot {
        argv.push(OsString::from("--setenv"));
        argv.push(OsString::from("LEAN_SYSROOT"));
        argv.push(root.as_os_str().to_os_string());
    }
    argv.push(OsString::from("--"));
    argv.push(lean_bin.as_os_str().to_os_string());
    for arg in lean_args {
        argv.push(arg.clone());
    }
    argv
}

/// Derives `LEAN_SYSROOT` from `<sysroot>/bin/lean` when present.
pub fn derive_lean_sysroot(lean_bin: &Path) -> Option<PathBuf> {
    let bin_dir = lean_bin.parent()?;
    if bin_dir.file_name() == Some(OsStr::new("bin")) {
        bin_dir.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

/// Constructs an isolated `Command` for compiling one Lean module.
/// Always clears inherited environment variables and applies Linux
/// `PR_SET_NO_NEW_PRIVS` + `RLIMIT_CORE=0` on the child process.
#[allow(clippy::too_many_arguments)]
pub fn build_lean_command(
    sandbox: &SandboxConfig,
    lean_bin: &Path,
    lean_args: &[OsString],
    project_dir: &Path,
    build_dir: &Path,
    lean_path: &str,
) -> Command {
    let sysroot = derive_lean_sysroot(lean_bin);
    let mut cmd = match &sandbox.mode {
        SandboxMode::Bwrap { bwrap_bin } => {
            let mut c = Command::new(bwrap_bin);
            c.env_clear();
            c.args(build_bwrap_args(
                lean_bin,
                lean_args,
                project_dir,
                build_dir,
                lean_path,
                sysroot.as_deref(),
                &sandbox.masked_secret_paths,
            ));
            c
        }
        SandboxMode::DirectUnsafe => {
            let mut c = Command::new(lean_bin);
            c.env_clear()
                .env("LEAN_PATH", lean_path)
                .current_dir(project_dir)
                .args(lean_args);
            if let Some(root) = &sysroot {
                c.env("LEAN_SYSROOT", root);
            }
            c
        }
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "linux")]
    apply_linux_pre_exec(&mut cmd);

    cmd
}

#[cfg(target_os = "linux")]
fn apply_linux_pre_exec(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: only async-signal-safe syscalls (`prctl`, `setrlimit`) are called
    // between `fork` and `exec`.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let zero_core = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &zero_core) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_and_cli_agree_on_platform_isolation() {
        #[cfg(target_os = "linux")]
        let expected = SandboxMode::Bwrap {
            bwrap_bin: PathBuf::from("/usr/bin/bwrap"),
        };
        #[cfg(not(target_os = "linux"))]
        let expected = SandboxMode::DirectUnsafe;
        let parsed = parse_sandbox_config(None, None, vec![]).unwrap();
        assert_eq!(parsed.mode, expected);
        assert_eq!(SandboxConfig::default().mode, expected);
    }

    #[test]
    fn bwrap_argv_enforces_full_isolation_ro_project_rw_build_and_masks_secret_files() {
        let tmp = tempfile::tempdir().unwrap();
        let secret_file = tmp.path().join("synthetic-receipt.key");
        let cache_dir = tmp.path().join("olean-cache");
        std::fs::write(&secret_file, "SYNTHETIC_DUMMY_KEY_NOT_REAL\n").unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        let argv = build_bwrap_args(
            Path::new("/opt/lean/bin/lean"),
            &[
                OsString::from("-DautoImplicit=false"),
                OsString::from("-o"),
                OsString::from("/work/build/ProofMeshTask/Root.olean"),
                OsString::from("/work/project/ProofMeshTask/Root.lean"),
            ],
            Path::new("/work/project"),
            Path::new("/work/build"),
            "/work/build:/opt/mathlib",
            Some(Path::new("/opt/lean")),
            &[secret_file.clone(), cache_dir.clone()],
        );
        let strs: Vec<String> = argv
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let refs: Vec<&str> = strs.iter().map(String::as_str).collect();

        for flag in [
            "--unshare-user",
            "--unshare-net",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--new-session",
            "--die-with-parent",
            "--clearenv",
        ] {
            assert!(refs.contains(&flag), "missing {flag} in {refs:?}");
        }
        assert!(refs.windows(2).any(|w| w == ["--cap-drop", "ALL"]));
        assert!(refs.windows(3).any(|w| w == ["--ro-bind", "/", "/"]));
        assert!(refs.windows(2).any(|w| w == ["--dev", "/dev"]));
        assert!(refs.windows(2).any(|w| w == ["--proc", "/proc"]));
        assert!(refs.windows(2).any(|w| w == ["--tmpfs", "/tmp"]));
        assert!(refs
            .windows(3)
            .any(|w| w == ["--bind", "/work/build", "/work/build"]));
        assert!(
            !refs
                .windows(3)
                .any(|w| w == ["--bind", "/work/project", "/work/project"]),
            "project_dir must NEVER be mounted writable: {refs:?}"
        );
        assert!(refs
            .windows(3)
            .any(|w| w == ["--setenv", "LEAN_PATH", "/work/build:/opt/mathlib"]));
        assert!(refs
            .windows(3)
            .any(|w| w == ["--setenv", "LEAN_SYSROOT", "/opt/lean"]));

        let canonical_secret = std::fs::canonicalize(&secret_file)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let canonical_cache = std::fs::canonicalize(&cache_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            refs.windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", canonical_secret.as_str()]),
            "secret file must be masked with /dev/null: {refs:?}"
        );
        assert!(
            refs.windows(2)
                .any(|w| w == ["--tmpfs", canonical_cache.as_str()]),
            "cache_dir must be masked with --tmpfs inside bwrap: {refs:?}"
        );
        assert!(
            !refs
                .iter()
                .any(|s| s.contains(ENV_AUTH_TOKEN) || s.contains(ENV_RECEIPT_KEY)),
            "credential env names must never appear in bwrap argv: {refs:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn synthetic_probe_confirms_child_cannot_read_scrubbed_credentials_and_sets_no_new_privs() {
        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        let build_dir = tmp.path().join("build");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&build_dir).unwrap();

        // Populate harmless synthetic env values (NOT real secrets) to prove
        // `env_clear()` prevents child inheritance even before scrubbing.
        let synthetic_token = "SYNTHETIC_PROBE_TOKEN_DO_NOT_USE_000000";
        let synthetic_key = "SYNTHETIC_PROBE_KEY_DO_NOT_USE_111111";
        std::env::set_var(ENV_AUTH_TOKEN, synthetic_token);
        std::env::set_var(ENV_RECEIPT_KEY, synthetic_key);

        let probe_script = concat!(
            "printf 'TOKEN=%s\\nKEY=%s\\nLEAN_PATH=%s\\n' ",
            "\"${PM_MULTI_MERGE_TOKEN:-}\" \"${PM_MULTI_MERGE_RECEIPT_KEY:-}\" \"${LEAN_PATH:-}\"; ",
            "grep -E '^NoNewPrivs:' /proc/self/status || true; ",
            "echo \"CORE=$(ulimit -c)\""
        );
        let sandbox = SandboxConfig {
            mode: SandboxMode::DirectUnsafe,
            masked_secret_paths: Vec::new(),
        };
        let mut cmd = build_lean_command(
            &sandbox,
            Path::new("/bin/sh"),
            &[OsString::from("-c"), OsString::from(probe_script)],
            &project_dir,
            &build_dir,
            "/synthetic/mathlib",
        );
        let out = cmd.output().expect("spawn synthetic probe");
        scrub_secret_env_vars();

        assert!(out.status.success(), "probe failed: {:?}", out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains(synthetic_token) && !stdout.contains(synthetic_key),
            "child process leaked synthetic credential env var: {stdout}"
        );
        assert!(
            stdout.contains("TOKEN=\n"),
            "expected empty TOKEN: {stdout}"
        );
        assert!(stdout.contains("KEY=\n"), "expected empty KEY: {stdout}");
        assert!(
            stdout.contains("LEAN_PATH=/synthetic/mathlib\n"),
            "expected LEAN_PATH: {stdout}"
        );
        assert!(
            stdout.contains("NoNewPrivs:\t1"),
            "expected PR_SET_NO_NEW_PRIVS=1: {stdout}"
        );
        assert!(
            stdout.contains("CORE=0"),
            "expected RLIMIT_CORE=0: {stdout}"
        );
        assert!(std::env::var(ENV_AUTH_TOKEN).is_err());
        assert!(std::env::var(ENV_RECEIPT_KEY).is_err());
    }
}
