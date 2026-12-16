//! Goldbach status evidence and bounded command execution.
//! The operator supplies a trusted executable and its working directory. Neither
//! is discovered from a checkout, environment variable, or remote request.

use serde_json::Value;
use std::{
    fmt,
    io::{self, PipeReader, PipeWriter, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Upper bound from the legacy gateway's command timeout.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(300);
/// Combined stdout and stderr budget. Only stdout is retained for parsing.
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Safe to report without exposing the executable, working directory, OS
/// diagnostics, or either stream from the child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusError {
    InvalidInput,
    Spawn,
    Io,
    TimedOut,
    OutputLimit,
    UnsuccessfulExit,
    InvalidJson,
    InvalidStatus,
    /// Upstream answered 429 with a retry window in seconds. Only produced by
    /// the catalogue reader, parsed from the child's stderr.
    RateLimited(u64),
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "invalid status command configuration",
            Self::Spawn => "cannot start status command",
            Self::Io => "status command I/O failed",
            Self::TimedOut => "status command timed out",
            Self::OutputLimit => "status command output exceeded the limit",
            Self::UnsuccessfulExit => "status command failed",
            Self::RateLimited(_) => "status command rate limited",
            Self::InvalidJson => "invalid status JSON",
            Self::InvalidStatus => "invalid status fields",
        })
    }
}

impl std::error::Error for StatusError {}

/// Run exactly `executable status --json` once, with an empty environment and
/// null stdin. Both paths must be absolute and the timeout in (0, 300s].
/// This is blocking. Call from a blocking thread when used in an async host.
/// The executable is trusted to honor the read-only command and keep any
/// helpers in its process group.
///
/// Returns only the fields consumed by `pm_domain::goldbach_receipt::Observation`.
/// The caller still needs independent local evidence and domain reconciliation.
pub fn read_status(
    executable: &Path,
    directory: &Path,
    timeout: Duration,
) -> Result<Value, StatusError> {
    let (bytes, _) = read_command(
        executable,
        directory,
        timeout,
        &["status", "--json"],
        MAX_OUTPUT_BYTES,
        None,
    )
    .map_err(|(error, _)| error)?;
    parse_status(&bytes)
}

/// Explicit site binding prevents a standalone CLI from choosing its own
/// default when looking up a credential-bearing checkout.
pub fn read_status_at(
    executable: &Path,
    directory: &Path,
    site: &str,
) -> Result<Value, StatusError> {
    let url = reqwest::Url::parse(site).map_err(|_| StatusError::InvalidInput)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(StatusError::InvalidInput);
    }
    let (bytes, _) = read_command(
        executable,
        directory,
        Duration::from_secs(30),
        &["status", "--json"],
        MAX_OUTPUT_BYTES,
        Some(url.as_str().trim_end_matches('/')),
    )
    .map_err(|(error, _)| error)?;
    parse_status(&bytes)
}

/// Only invoke the trusted CLI's public, read-only Goldbach listing command.
pub(crate) fn read_catalogue(executable: &Path, site: &str) -> Result<Value, StatusError> {
    let directory = executable.parent().ok_or(StatusError::InvalidInput)?;
    let (bytes, _stderr) = match read_command(
        executable,
        directory,
        Duration::from_secs(120),
        &["catalogue-status", "--problem", "goldbach"],
        16 * 1024 * 1024,
        Some(site),
    ) {
        Ok(pair) => pair,
        Err((StatusError::UnsuccessfulExit, stderr)) => {
            if let Some(seconds) = rate_limit_hint(&stderr) {
                return Err(StatusError::RateLimited(seconds));
            }
            return Err(StatusError::UnsuccessfulExit);
        }
        Err((error, _)) => return Err(error),
    };
    serde_json::from_slice(&bytes).map_err(|_| StatusError::InvalidJson)
}

/// Surface the upstream rate-limit window from the trusted CLI's stderr so the
/// sync loop can back off instead of hammering a 429. Only consulted on an
/// unsuccessful exit; a 429 without a retry window falls back to 60 seconds.
pub fn rate_limit_hint(stderr: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(stderr).ok()?.to_ascii_lowercase();
    if !text.contains("429") {
        return None;
    }
    for token in ["retry-after", "retry_after", "retry after", "retry in"] {
        if let Some(at) = text.find(token) {
            let digits: String = text[at + token.len()..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(seconds) = digits.parse::<u64>() {
                return Some(seconds.clamp(1, 3600));
            }
            return Some(60);
        }
    }
    Some(60)
}

/// `read_command` returns stdout plus stderr; failures keep whatever stderr
/// the child managed to write so callers can surface rate-limit hints.
type CommandOutput = (Vec<u8>, Vec<u8>);
type CommandError = (StatusError, Vec<u8>);

pub(crate) fn read_command(
    executable: &Path,
    directory: &Path,
    timeout: Duration,
    args: &[&str],
    budget: usize,
    site: Option<&str>,
) -> Result<CommandOutput, CommandError> {
    if !executable.is_absolute()
        || !directory.is_absolute()
        || timeout.is_zero()
        || timeout > MAX_TIMEOUT
    {
        return Err((StatusError::InvalidInput, Vec::new()));
    }
    let deadline = Instant::now() + timeout;
    let (stdout, out) = pipe().map_err(|error| (error, Vec::new()))?;
    let (stderr, err) = pipe().map_err(|error| (error, Vec::new()))?;
    time_left(deadline).map_err(|error| (error, Vec::new()))?;
    let mut command = Command::new(executable);
    command.env_clear();
    if let Some(site) = site {
        command.env("GOLDBACH_SITE", site);
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
    let child = command
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0)
        .spawn()
        .map_err(|_| (StatusError::Spawn, Vec::new()))?;

    // Release the parent copies of the pipe writers before waiting for EOF.
    drop(command);
    let output = capture([stdout, stderr], deadline, budget);
    // Always stop helpers and reap the leader, including on overflow or I/O failure.
    let exit = finish(child, deadline, output.is_err());
    let (bytes, err_bytes) = output.map_err(|error| (error, Vec::new()))?;
    time_left(deadline).map_err(|error| (error, err_bytes.clone()))?;
    exit.map_err(|error| (error, err_bytes.clone()))?;
    Ok((bytes, err_bytes))
}

fn time_left(deadline: Instant) -> Result<Duration, StatusError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(StatusError::TimedOut)
}

fn pipe() -> Result<(PipeReader, PipeWriter), StatusError> {
    let (reader, writer) = io::pipe().map_err(|_| StatusError::Io)?;
    // SAFETY: the fresh read end is owned here. This leaves the writer blocking.
    if unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(StatusError::Io);
    }
    Ok((reader, writer))
}

fn capture(
    mut streams: [PipeReader; 2],
    deadline: Instant,
    mut remaining: usize,
) -> Result<(Vec<u8>, Vec<u8>), StatusError> {
    let mut fds = streams.each_ref().map(|stream| libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    let mut bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let mut chunk = [0; 8192];
    while fds.iter().any(|fd| fd.fd >= 0) {
        let left = time_left(deadline)?;
        let millis = left.as_nanos().div_ceil(1_000_000) as libc::c_int;
        // SAFETY: fds borrows both live readers. poll ignores negative fds.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, millis) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(StatusError::Io);
        }
        time_left(deadline)?;
        // One nonblocking read per stream per turn keeps the deadline effective
        // even if a writer never stops or a descendant holds a pipe open.
        for (i, fd) in fds.iter_mut().enumerate() {
            if fd.revents == 0 {
                continue;
            }
            let limit = chunk.len().min(remaining + 1);
            match streams[i].read(&mut chunk[..limit]) {
                Ok(0) => fd.fd = -1,
                Ok(n) => {
                    remaining = remaining.checked_sub(n).ok_or(StatusError::OutputLimit)?;
                    if i == 0 {
                        bytes.extend_from_slice(&chunk[..n]);
                    } else {
                        err_bytes.extend_from_slice(&chunk[..n]);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return Err(StatusError::Io),
            }
        }
    }
    Ok((bytes, err_bytes))
}

fn finish(mut child: Child, deadline: Instant, abort: bool) -> Result<(), StatusError> {
    let pid = child.id() as libc::pid_t;
    // A child can close both pipes and continue running. Observe exit without
    // reaping so the group ID stays reserved until we have stopped its helpers.
    let mut outcome = loop {
        // SAFETY: waitid writes to a valid siginfo_t. A zero signal indicates
        // no waitable child under WNOHANG.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if unsafe { libc::waitid(libc::P_PID, pid as _, &mut info, flags) } < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ECHILD) {
                // Another reaper took ownership. Never signal a recycled ID.
                return Err(StatusError::Io);
            }
            if error.kind() != io::ErrorKind::Interrupted {
                break Err(StatusError::Io);
            }
        } else if abort || info.si_signo != 0 {
            break Ok(());
        }
        let Ok(left) = time_left(deadline) else {
            break Err(StatusError::TimedOut);
        };
        thread::sleep(Duration::from_millis(2).min(left));
    };
    // SAFETY: process_group(0) created a private group led by this unreaped child.
    if unsafe { libc::killpg(pid, libc::SIGKILL) } < 0 {
        if io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            outcome = Err(StatusError::Io);
        }
        // Never enter a blocking wait for a live child we failed to signal.
        if child.try_wait().map_err(|_| StatusError::Io)?.is_none() {
            child.kill().map_err(|_| StatusError::Io)?;
        }
    }
    let status = child.wait().map_err(|_| StatusError::Io)?;
    outcome?;
    if !status.success() {
        return Err(StatusError::UnsuccessfulExit);
    }
    Ok(())
}

// proofmesh/goldbach_gateway.py:351-386 decodes stdout as UTF-8 and applies
// str.strip() before reconcile calls json.loads() at line 1215.
fn normalize_status_stdout(bytes: &[u8]) -> Result<&str, StatusError> {
    let text = std::str::from_utf8(bytes).map_err(|_| StatusError::InvalidJson)?;
    // Python additionally treats ASCII information separators as whitespace.
    Ok(text.trim_matches(|c: char| c.is_whitespace() || matches!(c, '\x1c'..='\x1f')))
}

fn parse_status(bytes: &[u8]) -> Result<Value, StatusError> {
    let json = normalize_status_stdout(bytes)?;
    let mut doc: Value = serde_json::from_str(json).map_err(|_| StatusError::InvalidJson)?;
    let fields = doc.as_object_mut().ok_or(StatusError::InvalidStatus)?;
    // Check shape only. Identity, known states and receipt matching belong to
    // the domain, which also handles unconfirmed observations.
    const REQUIRED: [&str; 4] = ["gap", "kind", "handle", "state"];
    // The accepted verdict evidence used by the score capture: verdict,
    // points and run_id must survive normalization.
    const KEPT: [&str; 8] = [
        "gap",
        "kind",
        "handle",
        "state",
        "submission_id",
        "verdict",
        "points",
        "run_id",
    ];
    fields.retain(|name, _| KEPT.contains(&name.as_str()));
    if REQUIRED.iter().any(|name| !fields.contains_key(*name)) {
        return Err(StatusError::InvalidStatus);
    }
    for (name, value) in fields {
        match name.as_str() {
            // A working lease can have no receipt yet.
            "submission_id" if value.is_null() => continue,
            "gap" | "kind" | "handle" | "state" | "submission_id" => {
                let text = value.as_str().ok_or(StatusError::InvalidStatus)?;
                if (name != "submission_id" && text.is_empty())
                    || text.len() > 200
                    || text.chars().any(|c| c.is_control() || c.is_whitespace())
                {
                    return Err(StatusError::InvalidStatus);
                }
            }
            "verdict" => match value {
                Value::Null => {}
                Value::String(text) if text == "ACCEPTED" || text == "REJECTED" => {}
                _ => return Err(StatusError::InvalidStatus),
            },
            "points" => {
                if value.is_null() {
                    continue;
                }
                let points = value.as_f64().ok_or(StatusError::InvalidStatus)?;
                if !points.is_finite() || points < 0. {
                    return Err(StatusError::InvalidStatus);
                }
            }
            "run_id" => {
                if value.is_null() {
                    continue;
                }
                if value.as_u64().filter(|run| *run > 0).is_none() {
                    return Err(StatusError::InvalidStatus);
                }
            }
            _ => return Err(StatusError::InvalidStatus),
        }
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, DirBuilder},
        os::unix::fs::{symlink, DirBuilderExt},
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const STATUS: &str = r#"{"gap":"L-demo","kind":"prove","handle":"Team","state":"checking","submission_id":"id-1"}"#;
    const TIMEOUT: Duration = Duration::from_secs(3);

    struct Fixture {
        executable: PathBuf,
        directory: PathBuf,
    }

    impl Fixture {
        fn new(script: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let directory = std::env::current_exe().unwrap().with_file_name(format!(
                "pm-status-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            DirBuilder::new().mode(0o700).create(&directory).unwrap();
            let executable = directory.join("simulated cli;literal");
            fs::write(directory.join("scenario.sh"), format!("{script}\n")).unwrap();
            symlink(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/status-runner.sh"
                ),
                &executable,
            )
            .unwrap();
            Self {
                executable,
                directory,
            }
        }

        fn run(&self, timeout: Duration) -> Result<Value, StatusError> {
            read_status(&self.executable, &self.directory, timeout)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.directory).unwrap();
        }
    }

    #[test]
    fn invokes_only_status_in_supplied_directory_and_returns_minimal_evidence() {
        let cli = Fixture::new(
            r#"
            test "$#" = 2
            test "$1" = status
            test "$2" = --json
            test -f './simulated cli;literal'
            test -z "${CARGO_MANIFEST_DIR+x}"
            if read -r line; then exit 10; fi
            printf '%s' '{"gap":"L-demo","kind":"prove","handle":"Team","state":"checking",'
            printf '%131072s' 'synthetic-stderr' >&2
            echo '"submission_id":"id-1","diagnostic":"synthetic-diagnostic","extra":{"private":1}}'
        "#,
        );
        let status = cli.run(TIMEOUT).unwrap();
        assert_eq!(status, serde_json::from_str::<Value>(STATUS).unwrap());
    }

    #[test]
    fn requires_explicit_paths_and_bounded_timeout() {
        let cli = Fixture::new("exit 1");
        for (program, cwd, timeout) in [
            (Path::new("simulated"), cli.directory.as_path(), TIMEOUT),
            (cli.executable.as_path(), Path::new("."), TIMEOUT),
            (&cli.executable, &cli.directory, Duration::ZERO),
            (&cli.executable, &cli.directory, Duration::MAX),
        ] {
            assert_eq!(
                read_status(program, cwd, timeout),
                Err(StatusError::InvalidInput)
            );
        }
        let missing = cli.directory.join("synthetic-missing");
        assert_eq!(
            read_status(&missing, &cli.directory, TIMEOUT),
            Err(StatusError::Spawn)
        );
        assert_eq!(
            read_status(&cli.executable, &missing, TIMEOUT),
            Err(StatusError::Spawn)
        );
    }

    #[test]
    fn failures_never_return_child_text_or_accept_partial_success() {
        for (script, expected) in [
            (
                "echo synthetic-detail >&2".to_owned(),
                StatusError::InvalidJson,
            ),
            (
                format!("echo '{STATUS}'; echo synthetic-detail >&2; exit 17"),
                StatusError::UnsuccessfulExit,
            ),
            (
                format!("echo '{STATUS}'; kill -KILL $$"),
                StatusError::UnsuccessfulExit,
            ),
            (
                format!("echo '{STATUS}'; echo synthetic-trailer"),
                StatusError::InvalidJson,
            ),
            ("printf '\\377'".to_owned(), StatusError::InvalidJson),
            ("echo '[]'".to_owned(), StatusError::InvalidStatus),
        ] {
            let error = Fixture::new(&script).run(TIMEOUT).unwrap_err();
            assert_eq!(error, expected);
            let report = format!("{error:?} {error}");
            assert!(!report.contains("synthetic"));
            assert!(!report.contains("simulated"));
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn strips_python_whitespace_only_around_status_json() {
        let padded = format!("\u{a0}\x0b\x1c{STATUS}\x1d\x1e\x1f\u{3000}\r\n");
        assert_eq!(normalize_status_stdout(padded.as_bytes()), Ok(STATUS));
        assert_eq!(
            parse_status(padded.as_bytes()),
            Ok(serde_json::from_str::<Value>(STATUS).unwrap())
        );
        let padded_id = STATUS.replace("id-1", "\u{a0}id-1");
        assert_eq!(
            parse_status(padded_id.as_bytes()),
            Err(StatusError::InvalidStatus)
        );
    }

    #[test]
    fn normalization_preserves_strict_json_boundaries() {
        for raw in [
            "\u{a0}\x1c".to_owned(),
            format!("\u{feff}{STATUS}"),
            format!("{STATUS}\x1e{STATUS}"),
            STATUS.replacen(',', ",\u{a0}", 1),
        ] {
            assert_eq!(parse_status(raw.as_bytes()), Err(StatusError::InvalidJson));
        }
        assert_eq!(parse_status(b"\xff{}"), Err(StatusError::InvalidJson));
    }

    #[test]
    fn rejects_malformed_fields_but_preserves_an_unconfirmed_status() {
        let status: Value = serde_json::from_str(STATUS).unwrap();
        for name in ["gap", "kind", "handle", "state", "submission_id"] {
            for invalid in [
                Value::Bool(false),
                Value::from("bad\nvalue"),
                Value::from("x".repeat(201)),
            ] {
                let mut doc = status.clone();
                doc[name] = invalid;
                assert_eq!(
                    parse_status(doc.to_string().as_bytes()),
                    Err(StatusError::InvalidStatus)
                );
            }
            let mut doc = status.clone();
            doc["state"] = Value::from("working");
            doc.as_object_mut().unwrap().remove(name);
            let result = parse_status(doc.to_string().as_bytes());
            if name == "submission_id" {
                assert_eq!(result, Ok(doc));
            } else {
                assert_eq!(result, Err(StatusError::InvalidStatus));
            }
        }
    }

    #[test]
    fn preserves_accepted_verdict_evidence_and_rejects_bad_types() {
        let mut doc: Value = serde_json::from_str(STATUS).unwrap();
        doc["state"] = Value::from("accepted");
        doc["verdict"] = Value::from("ACCEPTED");
        doc["points"] = serde_json::json!(100);
        doc["run_id"] = serde_json::json!(42);
        doc["diagnostic"] = Value::from("private-diagnostic");
        let parsed = parse_status(doc.to_string().as_bytes()).unwrap();
        assert_eq!(parsed["verdict"], "ACCEPTED");
        assert_eq!(parsed["points"], 100);
        assert_eq!(parsed["run_id"], 42);
        // Unknown fields are stripped, never leaked into the observation.
        assert!(parsed.get("diagnostic").is_none());

        for (field, bad) in [
            ("verdict", Value::from("MAYBE")),
            ("verdict", Value::from(false)),
            ("points", Value::from("100")),
            ("points", serde_json::json!(-1)),
            ("run_id", serde_json::json!(0)),
            ("run_id", serde_json::json!(-3)),
            ("run_id", Value::from("42")),
        ] {
            let mut broken = doc.clone();
            broken[field] = bad;
            assert_eq!(
                parse_status(broken.to_string().as_bytes()),
                Err(StatusError::InvalidStatus),
                "{field} must reject the malformed value"
            );
        }
        // Null verdict/points/run_id (e.g. still working) stays acceptable.
        let mut working: Value = serde_json::from_str(STATUS).unwrap();
        working["state"] = Value::from("working");
        working["verdict"] = Value::Null;
        working["points"] = Value::Null;
        working["run_id"] = Value::Null;
        assert!(parse_status(working.to_string().as_bytes()).is_ok());
    }

    #[test]
    fn counts_both_streams_and_kills_a_writer_on_overflow() {
        // Larger than a pipe. Exercise incremental reads, including the byte
        // immediately after a complete, exactly-at-limit JSON document.
        let full = format!("printf '%{MAX_OUTPUT_BYTES}s' '{STATUS}'");
        let status = Fixture::new(&full).run(TIMEOUT).unwrap();
        assert_eq!(status["submission_id"], "id-1");
        for script in [
            format!("{full}; printf ' '; exec /bin/sleep 6"),
            format!("{full}; printf ' ' >&2"),
            "while :; do printf '%8192s' '' >&2; done".to_owned(),
        ] {
            assert_eq!(
                Fixture::new(&script).run(TIMEOUT),
                Err(StatusError::OutputLimit)
            );
        }
    }

    #[test]
    fn steady_output_cannot_extend_the_deadline() {
        let cli = Fixture::new(
            r#"
            n=0
            while [ "$n" -lt 30 ]; do
                printf ' '
                /bin/sleep 0.1
                n=$((n+1))
            done
        "#,
        );
        let start = Instant::now();
        assert_eq!(
            cli.run(Duration::from_millis(350)),
            Err(StatusError::TimedOut)
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn deadline_covers_inherited_pipes_and_the_wait_after_eof() {
        let timeout = Duration::from_millis(250);
        // Even a successful leader can leave a helper with redirected pipes.
        let quiet = Fixture::new(&format!(
            "(/bin/sleep 0.5; : > survived) >/dev/null 2>&1 & echo '{STATUS}'"
        ));
        assert_eq!(quiet.run(TIMEOUT).unwrap()["submission_id"], "id-1");
        let helper = Fixture::new(&format!(
            "echo '{STATUS}'; (/bin/sleep 0.5; : > survived) & exit 0"
        ));
        let closed = Fixture::new(&format!(
            "echo '{STATUS}'; exec 1>&- 2>&-; exec /bin/sleep 6"
        ));
        let silent = Fixture::new("echo $$ > leader; exec /bin/sleep 6");
        for cli in [&helper, &closed, &silent] {
            let start = Instant::now();
            assert_eq!(cli.run(timeout), Err(StatusError::TimedOut));
            assert!(start.elapsed() >= timeout);
            assert!(start.elapsed() < Duration::from_secs(2));
        }
        assert!(!quiet.directory.join("survived").exists());
        assert!(!helper.directory.join("survived").exists());
        let pid: libc::pid_t = fs::read_to_string(silent.directory.join("leader"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid > 0);
        // SAFETY: query only the synthetic leader, without blocking or reading
        // a status buffer. A zombie would still be waitable.
        let waited = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(waited, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
